// Room and timeline model, built from /sync and /messages responses.
//
// Each Room keeps its current state (type -> state_key -> event), a timeline
// of TimelineEvent objects in display order, and the relations that change
// how events show: edits (m.replace), reactions (m.annotation), replies and
// redactions. Relations that arrive before their target are parked in
// `pendingRelations` and applied when the target loads.

import { localpart } from './util.js';

export class TimelineEvent {
  constructor(raw) {
    this.raw = raw;
    this.id = raw.event_id;
    this.sender = raw.sender;
    this.ts = raw.origin_server_ts || Date.now();
    this.stateKey = raw.state_key;
    this.txnId = (raw.unsigned && raw.unsigned.transaction_id) || null;
    // For encrypted events these are replaced once decrypted.
    this.type = raw.type;
    this.content = raw.content || {};
    this.encrypted = raw.type === 'm.room.encrypted';
    this.decrypted = false;
    this.decryptError = null;
    this.shield = null;
    this.redacted = !!(raw.unsigned && raw.unsigned.redacted_because) || (raw.content && Object.keys(raw.content).length === 0 && raw.type !== 'm.room.encrypted' && !raw.state_key);
    this.edit = null; // latest TimelineEvent replacing this one
    this.reactions = new Map(); // key -> Map(eventId -> sender)
    this.status = null; // local echo: 'sending' | 'failed'
  }

  /** Content to display: the latest edit's m.new_content when there is one. */
  displayContent() {
    if (this.redacted) return {};
    if (this.edit && this.edit.content['m.new_content']) return this.edit.content['m.new_content'];
    return this.content;
  }

  relation() { return this.content['m.relates_to'] || null; }

  replyTo() {
    const r = this.relation();
    return (r && r['m.in_reply_to'] && r['m.in_reply_to'].event_id) || null;
  }

  isState() { return this.stateKey !== undefined; }
}

export class Room {
  constructor(id, client) {
    this.id = id;
    this.client = client;
    this.membership = 'join';
    this.state = new Map();
    this.inviteState = new Map();
    this.timeline = [];
    this.byId = new Map();
    this.pendingRelations = new Map(); // target id -> [TimelineEvent]
    this.prevBatch = null;
    this.reachedStart = false;
    this.summary = {};
    this.unread = { notifications: 0, highlights: 0 };
    this.typing = [];
    this.receipts = new Map(); // userId -> { eventId, ts }
    this.fullyRead = null;
    this.tags = {};
    this.membersLoaded = false;
    this.lastActive = 0;
  }

  // ── State ─────────────────────────────────────────────────────

  setState(ev) {
    if (!this.state.has(ev.type)) this.state.set(ev.type, new Map());
    this.state.get(ev.type).set(ev.state_key, ev);
  }

  stateContent(type, key = '') {
    const ev = (this.membership === 'invite' ? this.inviteState : this.state).get(type)?.get(key)
      || this.state.get(type)?.get(key);
    return ev ? ev.content || {} : null;
  }

  encryption() { return this.stateContent('m.room.encryption'); }
  isEncrypted() { return !!(this.encryption() && this.encryption().algorithm); }
  historyVisibility() { return (this.stateContent('m.room.history_visibility') || {}).history_visibility || 'shared'; }
  topic() { return (this.stateContent('m.room.topic') || {}).topic || ''; }
  isSpace() { return (this.stateContent('m.room.create') || {}).type === 'm.space'; }

  member(userId) { return this.stateContent('m.room.member', userId); }
  membershipOf(userId) { return (this.member(userId) || {}).membership || null; }

  members(which = ['join']) {
    const out = [];
    const map = this.state.get('m.room.member') || new Map();
    for (const [uid, ev] of map) if (which.includes((ev.content || {}).membership)) out.push(uid);
    return out;
  }

  /** Users whose devices get the room key: joined, plus invited unless history is joined-only. */
  encryptionTargets() {
    const which = this.historyVisibility() === 'joined' ? ['join'] : ['join', 'invite'];
    return this.members(which);
  }

  displayName(userId) {
    const m = this.member(userId);
    const name = (m && m.displayname) || this.client.profileName(userId) || localpart(userId);
    return String(name);
  }

  avatarOf(userId) {
    const m = this.member(userId);
    return (m && m.avatar_url) || this.client.profileAvatar(userId) || null;
  }

  isDirect() { return this.client.directRoomIds().has(this.id); }

  /** The other person in a DM, if there is one. */
  dmPartner() {
    const listed = this.client.directPartner(this.id);
    if (listed) return listed;
    const heroes = this.summary['m.heroes'] || [];
    return heroes[0] || this.members(['join', 'invite']).find(u => u !== this.client.userId) || null;
  }

  name() {
    const n = (this.stateContent('m.room.name') || {}).name;
    if (n) return n;
    const alias = (this.stateContent('m.room.canonical_alias') || {}).alias;
    if (alias) return alias;
    const heroes = (this.summary['m.heroes'] || []).filter(u => u !== this.client.userId);
    const others = heroes.length ? heroes : this.members(['join', 'invite']).filter(u => u !== this.client.userId);
    if (others.length) {
      const names = others.slice(0, 3).map(u => this.displayName(u));
      const total = (this.summary['m.joined_member_count'] || 0) + (this.summary['m.invited_member_count'] || 0) - 1;
      return total > names.length ? `${names.join(', ')} and ${total - names.length} others` : names.join(', ');
    }
    if (this.membership === 'invite') {
      const inviter = this.inviter();
      if (inviter) return this.displayName(inviter);
    }
    return 'Empty room';
  }

  avatar() {
    const a = (this.stateContent('m.room.avatar') || {}).url;
    if (a) return a;
    if (this.isDirect()) {
      const p = this.dmPartner();
      if (p) return this.avatarOf(p);
    }
    return null;
  }

  inviter() {
    const m = this.inviteState.get('m.room.member')?.get(this.client.userId);
    return m ? m.sender : null;
  }

  powerLevel(userId) {
    const pl = this.stateContent('m.room.power_levels') || {};
    const users = pl.users || {};
    return userId in users ? users[userId] : (pl.users_default || 0);
  }

  canSend(type = 'm.room.message') {
    const pl = this.stateContent('m.room.power_levels');
    if (!pl) return true;
    const need = (pl.events && type in pl.events) ? pl.events[type] : (pl.events_default || 0);
    return this.powerLevel(this.client.userId) >= need;
  }

  canRedactOthers() {
    const pl = this.stateContent('m.room.power_levels') || {};
    return this.powerLevel(this.client.userId) >= (pl.redact ?? 50);
  }

  // ── Timeline ──────────────────────────────────────────────────

  /** Adds raw events at the end (live) or the start (back-pagination). Returns new TimelineEvents. */
  addEvents(raws, { toStart = false } = {}) {
    const added = [];
    const list = toStart ? [...raws] : raws;
    for (const raw of list) {
      if (!raw || !raw.event_id) continue;
      // Replace our own local echo with the real event.
      const txn = raw.unsigned && raw.unsigned.transaction_id;
      if (txn) {
        const echo = this.timeline.find(e => e.status && e.txnId === txn);
        if (echo) {
          this.byId.delete(echo.id);
          echo.raw = raw; echo.id = raw.event_id; echo.ts = raw.origin_server_ts || echo.ts; echo.status = null;
          if (raw.type === 'm.room.encrypted') echo.encrypted = true; // content stays the clear local copy
          this.byId.set(echo.id, echo);
          this.client.emit('event-updated', this, echo);
          continue;
        }
      }
      if (this.byId.has(raw.event_id)) continue;
      const ev = new TimelineEvent(raw);
      this.byId.set(ev.id, ev);
      if (!toStart && raw.state_key !== undefined) this.setState(raw);
      added.push(ev);
    }
    if (toStart) this.timeline.unshift(...added.reverse());
    else this.timeline.push(...added);
    for (const ev of added) this.applyRelations(ev);
    if (!toStart && added.length) this.lastActive = Math.max(this.lastActive, added[added.length - 1].ts);
    return added;
  }

  /** Drops the timeline after a limited sync (a gap): the UI reloads it. */
  resetTimeline(prevBatch) {
    this.timeline = [];
    this.byId = new Map();
    this.pendingRelations = new Map();
    this.prevBatch = prevBatch;
    this.reachedStart = false;
  }

  /** Applies an event's effect on others, and any parked relations targeting it. */
  applyRelations(ev) {
    const parked = this.pendingRelations.get(ev.id);
    if (parked) {
      this.pendingRelations.delete(ev.id);
      for (const rel of parked) this.relate(rel, ev);
    }
    if (ev.encrypted && !ev.decrypted) return; // its own relation is inside the ciphertext
    let targetId = null;
    if (ev.type === 'm.room.redaction') targetId = ev.raw.redacts || (ev.content && ev.content.redacts);
    else {
      const r = ev.relation();
      if (r && (r.rel_type === 'm.replace' || r.rel_type === 'm.annotation')) targetId = r.event_id;
    }
    if (!targetId) return;
    const target = this.byId.get(targetId);
    if (target) this.relate(ev, target);
    else {
      if (!this.pendingRelations.has(targetId)) this.pendingRelations.set(targetId, []);
      this.pendingRelations.get(targetId).push(ev);
    }
  }

  relate(ev, target) {
    if (ev.type === 'm.room.redaction') {
      target.redacted = true;
      target.content = {};
      target.edit = null;
      target.reactions.clear();
      // A redacted reaction is removed from its target.
      const r = target.raw.content && target.raw.content['m.relates_to'];
      if (target.type === 'm.reaction' && r) {
        const t = this.byId.get(r.event_id);
        if (t && t.reactions.has(r.key)) {
          t.reactions.get(r.key).delete(target.id);
          if (!t.reactions.get(r.key).size) t.reactions.delete(r.key);
          this.client.emit('event-updated', this, t);
        }
      }
      this.client.emit('event-updated', this, target);
      return;
    }
    if (ev.redacted) return;
    const r = ev.relation();
    if (r.rel_type === 'm.replace') {
      if (ev.sender !== target.sender) return; // only the author can edit
      if (!target.edit || target.edit.ts <= ev.ts) target.edit = ev;
    } else if (r.rel_type === 'm.annotation' && r.key) {
      if (!target.reactions.has(r.key)) target.reactions.set(r.key, new Map());
      target.reactions.get(r.key).set(ev.id, ev.sender);
    }
    this.client.emit('event-updated', this, target);
  }

  /** Events shown as rows (relations and redactions only modify other rows). */
  visibleEvents() {
    return this.timeline.filter(ev => isVisible(ev));
  }

  lastMessage() {
    for (let i = this.timeline.length - 1; i >= 0; i--) {
      const ev = this.timeline[i];
      if (isVisible(ev) && !ev.isState()) return ev;
    }
    return null;
  }

  myReaction(target, key) {
    const m = target.reactions.get(key);
    if (!m) return null;
    for (const [id, sender] of m) if (sender === this.client.userId) return id;
    return null;
  }
}

const HIDDEN_STATE = new Set(['m.room.power_levels', 'm.room.join_rules', 'm.room.history_visibility', 'm.room.guest_access',
  'm.room.server_acl', 'm.space.child', 'm.space.parent', 'm.room.pinned_events', 'im.vector.modular.widgets',
  'm.room.canonical_alias', 'org.matrix.msc3401.call', 'org.matrix.msc3401.call.member', 'm.call.member', 'm.room.third_party_invite']);

export function isVisible(ev) {
  if (ev.type === 'm.room.redaction' || ev.type === 'm.reaction') return false;
  if (ev.isState()) return !HIDDEN_STATE.has(ev.type);
  const r = ev.relation();
  if (r && r.rel_type === 'm.replace') return false;
  if (ev.type === 'm.room.message' || ev.type === 'm.sticker' || ev.type === 'm.room.encrypted') return true;
  return false;
}
