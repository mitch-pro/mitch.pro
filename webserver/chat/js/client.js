// The sync loop and everything that changes rooms: sending (encrypted when the
// room is), local echoes, back-pagination, receipts, typing, membership.
//
// Events emitted (see Emitter in util.js):
//   'sync' ({ initial })                  after each sync is applied
//   'rooms'                               the room list changed (new, left, renamed, unread)
//   'timeline' (room, events, toStart)    new rows for a room
//   'timeline-reset' (room)               a gap: the room's timeline was dropped
//   'event-updated' (room, event)         decrypted, edited, reacted, redacted, sent
//   'typing' (room) / 'receipts' (room)
//   'to-device' (event)                   to-device events after decryption
//   'utd' (room, event)                   an event couldn't be decrypted
//   'error' (err) / 'status' ('ok' | 'offline')

import { Emitter, sleep } from './util.js';
import { Room, TimelineEvent } from './rooms.js';

const enc = encodeURIComponent;
const FILTER = JSON.stringify({
  room: {
    state: { lazy_load_members: true },
    timeline: { limit: 30, lazy_load_members: true },
  },
});
const PAGE_FILTER = JSON.stringify({ lazy_load_members: true });

export class Client extends Emitter {
  constructor(api, crypto, userId, deviceId) {
    super();
    this.api = api;
    this.crypto = crypto;
    this.userId = userId;
    this.deviceId = deviceId;
    this.rooms = new Map();
    this.accountData = new Map();
    this.profiles = new Map();
    this.profileFetches = new Set();
    this.since = null;
    this.running = false;
    this.utd = new Map(); // session id -> Set of [room, event]
    this.lastReceipt = new Map();
    crypto.on('room-keys', keys => this.retryDecryption(keys));
  }

  // ── Sync ─────────────────────────────────────────────────────

  async start() {
    this.running = true;
    await this.crypto.start();
    let failures = 0;
    while (this.running) {
      try {
        const initial = !this.since;
        const q = `sync?filter=${enc(FILTER)}&timeout=${initial ? 0 : 30000}${this.since ? `&since=${enc(this.since)}` : ''}`;
        this.abort = new AbortController();
        const res = await this.api.get(q, { signal: this.abort.signal, retries: 0 });
        await this.applySync(res, initial);
        this.since = res.next_batch;
        if (failures) this.emit('status', 'ok');
        failures = 0;
      } catch (e) {
        if (!this.running) return;
        if (e.status === 401) { this.emit('error', e); return; }
        failures++;
        if (failures === 2) this.emit('status', 'offline');
        await sleep(Math.min(1000 * 2 ** failures, 30000));
      }
    }
  }

  stop() {
    this.running = false;
    if (this.abort) this.abort.abort();
  }

  room(id) { return this.rooms.get(id); }

  getRoom(id) {
    let r = this.rooms.get(id);
    if (!r) { r = new Room(id, this); this.rooms.set(id, r); }
    return r;
  }

  async applySync(res, initial) {
    // To-device first: room keys in it may be needed for this sync's timeline.
    const toDevice = await this.crypto.receiveSync(res);
    for (const ev of toDevice) this.emit('to-device', ev);

    for (const ev of (res.account_data && res.account_data.events) || []) this.accountData.set(ev.type, ev.content || {});
    let roomsChanged = initial;

    const rooms = res.rooms || {};
    for (const [id, data] of Object.entries(rooms.join || {})) {
      const room = this.getRoom(id);
      if (room.membership !== 'join') { room.membership = 'join'; room.inviteState = new Map(); roomsChanged = true; }
      Object.assign(room.summary, data.summary || {});
      for (const ev of (data.state && data.state.events) || []) room.setState(ev);
      const tl = data.timeline || {};
      if (tl.limited && room.timeline.length) {
        room.resetTimeline(tl.prev_batch);
        this.emit('timeline-reset', room);
      } else if (!room.prevBatch && !room.timeline.length) {
        room.prevBatch = tl.prev_batch || null;
      }
      const added = room.addEvents(tl.events || []);
      if (added.length) {
        roomsChanged = true;
        this.decryptAll(room, added);
        this.emit('timeline', room, added, false);
        if (added.some(e => e.type === 'm.room.member' || e.type === 'm.room.name' || e.type === 'm.room.avatar')) roomsChanged = true;
      }
      for (const ev of (data.ephemeral && data.ephemeral.events) || []) {
        if (ev.type === 'm.typing') { room.typing = (ev.content.user_ids || []).filter(u => u !== this.userId); this.emit('typing', room); }
        if (ev.type === 'm.receipt') {
          for (const [eventId, types] of Object.entries(ev.content || {})) {
            for (const [uid, info] of Object.entries(types['m.read'] || {})) room.receipts.set(uid, { eventId, ts: info.ts || 0 });
          }
          this.emit('receipts', room);
        }
      }
      for (const ev of (data.account_data && data.account_data.events) || []) {
        if (ev.type === 'm.fully_read') room.fullyRead = ev.content.event_id;
        if (ev.type === 'm.tag') { room.tags = ev.content.tags || {}; roomsChanged = true; }
      }
      const un = data.unread_notifications || {};
      const next = { notifications: un.notification_count || 0, highlights: un.highlight_count || 0 };
      if (next.notifications !== room.unread.notifications || next.highlights !== room.unread.highlights) {
        room.unread = next;
        roomsChanged = true;
      }
    }
    for (const [id, data] of Object.entries(rooms.invite || {})) {
      const room = this.getRoom(id);
      room.membership = 'invite';
      for (const ev of (data.invite_state && data.invite_state.events) || []) {
        if (!room.inviteState.has(ev.type)) room.inviteState.set(ev.type, new Map());
        room.inviteState.get(ev.type).set(ev.state_key, ev);
        if (ev.type === 'm.room.member' && ev.state_key === this.userId) room.lastActive = ev.origin_server_ts || Date.now();
      }
      roomsChanged = true;
    }
    for (const id of Object.keys(rooms.leave || {})) {
      if (this.rooms.delete(id)) roomsChanged = true;
    }
    if (roomsChanged || (res.account_data && res.account_data.events && res.account_data.events.length)) this.emit('rooms');
    this.emit('sync', { initial });
  }

  // ── Decryption ───────────────────────────────────────────────

  decryptAll(room, events) {
    for (const ev of events) if (ev.encrypted && !ev.decrypted) this.decryptEvent(room, ev);
  }

  async decryptEvent(room, ev) {
    try {
      const res = await this.crypto.decrypt(room.id, ev.raw);
      ev.type = res.type;
      ev.content = res.content;
      ev.shield = res.shield;
      ev.decrypted = true;
      ev.decryptError = null;
      if (ev.raw.unsigned && ev.raw.unsigned.redacted_because) ev.redacted = true;
      room.applyRelations(ev);
      this.emit('event-updated', room, ev);
    } catch (e) {
      ev.decryptError = { code: e.code, message: e.message, withheld: e.withheld };
      const sid = ev.raw.content && ev.raw.content.session_id;
      if (sid) {
        if (!this.utd.has(sid)) this.utd.set(sid, new Set());
        this.utd.get(sid).add([room, ev]);
      }
      this.emit('event-updated', room, ev);
      this.emit('utd', room, ev);
    }
  }

  /** New room keys arrived: retry the events that were waiting for them. */
  retryDecryption(keys) {
    for (const { sessionId } of keys) {
      const waiting = this.utd.get(sessionId);
      if (!waiting) continue;
      this.utd.delete(sessionId);
      for (const [room, ev] of waiting) if (!ev.decrypted) this.decryptEvent(room, ev);
    }
  }

  /** Retries every undecryptable event (after a backup restore). */
  retryAllDecryption() {
    const all = [...this.utd.values()];
    this.utd.clear();
    for (const set of all) for (const [room, ev] of set) if (!ev.decrypted) this.decryptEvent(room, ev);
  }

  // ── Account data and profiles ────────────────────────────────

  directRoomIds() {
    const d = this.accountData.get('m.direct') || {};
    const out = new Set();
    for (const ids of Object.values(d)) for (const id of ids || []) out.add(id);
    return out;
  }

  directPartner(roomId) {
    const d = this.accountData.get('m.direct') || {};
    for (const [uid, ids] of Object.entries(d)) if ((ids || []).includes(roomId)) return uid;
    return null;
  }

  profile(userId) {
    if (!this.profiles.has(userId) && !this.profileFetches.has(userId)) {
      this.profileFetches.add(userId);
      this.api.get(`profile/${enc(userId)}`).then(p => {
        this.profiles.set(userId, p || {});
        this.emit('profile', userId);
      }).catch(() => this.profiles.set(userId, {}));
    }
    return this.profiles.get(userId) || null;
  }

  profileName(userId) { const p = this.profiles.get(userId); return p && p.displayname; }
  profileAvatar(userId) { const p = this.profiles.get(userId); return p && p.avatar_url; }

  // ── Timeline loading ─────────────────────────────────────────

  /** Loads older events. Returns the number of events added. */
  async paginate(room, limit = 40) {
    if (room.reachedStart || room.paginating) return 0;
    if (!room.prevBatch) { room.reachedStart = true; return 0; }
    room.paginating = true;
    try {
      const res = await this.api.get(`rooms/${enc(room.id)}/messages?dir=b&limit=${limit}&from=${enc(room.prevBatch)}&filter=${enc(PAGE_FILTER)}`);
      for (const ev of res.state || []) {
        if (ev.type === 'm.room.member' && !room.member(ev.state_key)) room.setState(ev);
      }
      const added = room.addEvents(res.chunk || [], { toStart: true });
      room.prevBatch = res.end || null;
      if (!res.end || !(res.chunk || []).length) room.reachedStart = true;
      this.decryptAll(room, added);
      if (added.length) this.emit('timeline', room, added, true);
      return added.length;
    } finally {
      room.paginating = false;
    }
  }

  async loadMembers(room) {
    if (room.membersLoaded) return;
    const res = await this.api.get(`rooms/${enc(room.id)}/members?not_membership=leave`);
    for (const ev of res.chunk || []) room.setState(ev);
    room.membersLoaded = true;
    this.emit('members', room);
  }

  // ── Sending ──────────────────────────────────────────────────

  /**
   * Sends an event with a local echo. In encrypted rooms the full member list
   * is loaded first so the room key reaches everyone.
   */
  async send(room, type, content) {
    const txnId = this.api.txn();
    const echo = new TimelineEvent({
      event_id: `~${txnId}`, sender: this.userId, origin_server_ts: Date.now(), type, content,
      unsigned: { transaction_id: txnId },
    });
    echo.status = 'sending';
    echo.encrypted = room.isEncrypted();
    echo.decrypted = true;
    room.timeline.push(echo);
    room.byId.set(echo.id, echo);
    room.applyRelations(echo);
    this.emit('timeline', room, [echo], false);
    await this.transmit(room, echo, type, content, txnId);
    return echo;
  }

  async transmit(room, echo, type, content, txnId) {
    echo.status = 'sending';
    this.emit('event-updated', room, echo);
    try {
      let sendType = type;
      let payload = content;
      if (room.isEncrypted()) {
        await this.loadMembers(room);
        payload = await this.crypto.encrypt(room, type, content);
        sendType = 'm.room.encrypted';
      }
      const res = await this.api.sendEvent(room.id, sendType, payload, txnId);
      if (echo.status && res.event_id) {
        room.byId.delete(echo.id);
        echo.id = res.event_id;
        room.byId.set(echo.id, echo);
        // Relations from others can arrive (via sync) before our send returns.
        const parked = room.pendingRelations.get(echo.id);
        if (parked) { room.pendingRelations.delete(echo.id); for (const r of parked) room.relate(r, echo); }
      }
      echo.status = null;
    } catch (e) {
      console.warn('[chat] send failed', e);
      echo.status = 'failed';
      echo.error = e.message;
    }
    this.emit('event-updated', room, echo);
  }

  retry(room, echo) {
    return this.transmit(room, echo, echo.type, echo.content, echo.txnId);
  }

  discard(room, echo) {
    room.timeline = room.timeline.filter(e => e !== echo);
    room.byId.delete(echo.id);
    this.emit('timeline-reset', room);
  }

  async redact(room, ev, reason) {
    await this.api.redact(room.id, ev.id, reason);
  }

  async react(room, target, key) {
    const mine = room.myReaction(target, key);
    if (mine) {
      if (!mine.startsWith('~')) await this.api.redact(room.id, mine);
      return;
    }
    await this.send(room, 'm.reaction', { 'm.relates_to': { rel_type: 'm.annotation', event_id: target.id, key } });
  }

  sendReceipt(room) {
    const last = [...room.timeline].reverse().find(e => !e.status && !e.id.startsWith('~'));
    if (!last || this.lastReceipt.get(room.id) === last.id) return;
    this.lastReceipt.set(room.id, last.id);
    room.unread = { notifications: 0, highlights: 0 };
    this.emit('rooms');
    this.api.post(`rooms/${enc(room.id)}/read_markers`, { 'm.fully_read': last.id, 'm.read': last.id }).catch(() => {});
  }

  setTyping(room, typing) {
    this.api.put(`rooms/${enc(room.id)}/typing/${enc(this.userId)}`, typing ? { typing: true, timeout: 6000 } : { typing: false }).catch(() => {});
  }

  // ── Membership ───────────────────────────────────────────────

  async join(idOrAlias) {
    const res = await this.api.post(`join/${enc(idOrAlias)}`, {});
    return res.room_id;
  }

  async leave(room) {
    await this.api.post(`rooms/${enc(room.id)}/leave`, {});
    this.rooms.delete(room.id);
    this.emit('rooms');
  }

  async invite(room, userId) {
    await this.api.post(`rooms/${enc(room.id)}/invite`, { user_id: userId });
  }

  /** Opens (or creates) the encrypted DM with a site member, by handle or email. */
  async openDm(recipient) {
    const res = await fetch('/api/matrix/dm', {
      method: 'POST',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${this.api.token}`, 'X-Mitch-Requested-With': '1' },
      body: JSON.stringify({ recipient }),
    });
    const data = await res.json().catch(() => ({}));
    if (!res.ok || !data.roomId) throw new Error(data.error || 'Couldn\'t open this conversation.');
    return data.roomId;
  }

  async createRoom({ name, topic, encrypted, isPublic, spaceId }) {
    const initial = [];
    if (encrypted) initial.push({ type: 'm.room.encryption', state_key: '', content: { algorithm: 'm.megolm.v1.aes-sha2' } });
    if (spaceId) initial.push({ type: 'm.space.parent', state_key: spaceId, content: { via: ['mitch.pro'], canonical: true } });
    const res = await this.api.post('createRoom', {
      name, topic: topic || undefined, preset: isPublic ? 'public_chat' : 'private_chat',
      visibility: 'private', initial_state: initial,
    });
    if (spaceId) {
      await this.api.sendState(spaceId, 'm.space.child', res.room_id, { via: ['mitch.pro'] }).catch(() => {});
    }
    return res.room_id;
  }
}
