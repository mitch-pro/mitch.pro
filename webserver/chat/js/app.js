// Entry point for /chat/: signs in, starts encryption and sync, and drives the
// page (room list, room view, members, dialogs). See docs/chat-client.md.

import { el, local, localpart, timeAgo } from './util.js';
import { Api, MatrixError } from './api.js';
import { signIn, clearSession } from './session.js';
import { Crypto, deleteStore, sdk } from './crypto.js';
import { TimelineEvent } from './rooms.js';
import { Client } from './client.js';
import { Backup } from './backup.js';
import { TimelineView, avatar, mediaUrl, QUICK_REACTIONS } from './timeline.js';
import { Composer } from './composer.js';
import { modal, button, errorLine, confirmDialog, promptDialog, toast, Notices } from './ui.js';
import { decorate } from './cosmetics.js';
import { stripReplyFallback } from './format.js';

const SPACE_ALIAS = '#mitch.pro:mitch.pro';
const $ = sel => document.querySelector(sel);
const enc = encodeURIComponent;

class App {
  constructor() {
    this.root = $('#chat');
    this.status = $('#chat-status');
    this.current = null;
    this.filter = '';
    this.listQueued = false;
  }

  // ── Startup ──────────────────────────────────────────────────

  async start(retried = false) {
    this.trackTopbar();
    this.say('Signing in…');
    const s = await signIn();
    if (s.state === 'signed-out') return this.gate('Sign in to use chat.', el('a', { class: 'btn primary', href: `/api/sso/bridge?back=${enc(location.pathname + location.search + location.hash)}`, text: 'Sign in' }));
    if (s.state === 'approval') return this.gate(s.message || 'A moderator needs to approve your account before you can use chat.', el('a', { class: 'btn secondary', href: '/support/', text: 'Contact support' }));
    if (s.state === 'banned') return this.gate('This account can\'t use chat.');
    if (s.state !== 'ok') return this.gate(s.message || 'Couldn\'t sign in to chat.', button('Try again', () => location.reload(), 'primary'));
    if (s.previous && s.previous.deviceId) deleteStore(s.previous.deviceId);

    this.api = new Api(s.token);
    this.api.onUnauthorized = () => { clearSession(); location.reload(); };
    this.say('Loading encryption…');
    let crypto;
    try {
      crypto = await Crypto.create(this.api, s.userId, s.deviceId);
    } catch (e) {
      if (e.code === 'store-lost' && !retried) {
        // Start over as a new device; its keys come from backup or transfer.
        clearSession();
        return this.start(true);
      }
      console.error('[chat] crypto init failed', e);
      return this.gate('Encrypted chat couldn\'t start in this browser. Close other chat tabs and reload, or try another browser.', button('Reload', () => location.reload(), 'primary'));
    }
    this.client = new Client(this.api, crypto, s.userId, s.deviceId);
    this.buildLayout();
    this.backup = new Backup(this.client, this.notices);
    this.bindClient();
    this.say('Loading your conversations…');
    const first = new Promise(resolve => { const off = this.client.on('sync', () => { off(); resolve(); }); });
    this.client.start();
    await first;
    this.status.hidden = true;
    this.root.hidden = false;
    this.renderList();
    this.joinSpace();
    this.backup.run();
    await this.handleUrlRequest();
    window.addEventListener('hashchange', () => this.route());
    this.route();
  }

  say(text) { this.status.hidden = false; this.status.replaceChildren(el('p', { text })); }

  gate(text, action) {
    this.status.hidden = false;
    this.root.hidden = true;
    this.status.replaceChildren(el('div', { class: 'chat-gate panel' }, [el('h1', { text: 'Chat' }), el('p', { text }), action || null]));
  }

  /** The masthead's height varies; the chat fills the rest of the viewport. */
  trackTopbar() {
    if (this.topbarTracked) return;
    this.topbarTracked = true;
    const update = () => {
      const bar = document.getElementById('app-topbar');
      const h = bar ? bar.getBoundingClientRect().bottom : 0;
      document.documentElement.style.setProperty('--chat-top', `${Math.max(0, Math.round(h))}px`);
    };
    update();
    new MutationObserver(update).observe(document.body, { childList: true });
    window.addEventListener('resize', update);
    if (window.ResizeObserver) {
      const watch = () => { const bar = document.getElementById('app-topbar'); if (bar) new ResizeObserver(update).observe(bar); else setTimeout(watch, 200); };
      watch();
    }
  }

  async joinSpace() {
    const marker = `mitch_chat_space_joined:${this.client.userId}`;
    if (Date.now() - (Number(local.get(marker)) || 0) < 24 * 60 * 60 * 1000) return;
    try { await this.client.join(SPACE_ALIAS); local.set(marker, String(Date.now())); } catch (_) { /* the space may not exist on this server */ }
  }

  /** ?dm=<handle> (from Friends/Members pages) opens that DM. */
  async handleUrlRequest() {
    const params = new URLSearchParams(location.search);
    const dm = params.get('dm');
    if (!dm) return;
    history.replaceState(null, '', location.pathname + location.hash);
    try {
      const roomId = await this.client.openDm(dm);
      await this.waitForRoom(roomId);
      location.hash = `#/room/${enc(roomId)}`;
    } catch (e) {
      this.error(e);
    }
  }

  waitForRoom(roomId, ms = 15000) {
    if (this.client.room(roomId)?.membership === 'join') return Promise.resolve();
    return new Promise(resolve => {
      const t = setTimeout(done, ms);
      const off = this.client.on('sync', () => { if (this.client.room(roomId)?.membership === 'join') done(); });
      function done() { clearTimeout(t); off(); resolve(); }
    });
  }

  route() {
    const m = /^#\/room\/(.+)$/.exec(location.hash);
    const id = m ? decodeURIComponent(m[1]) : null;
    const room = id && this.client.room(id);
    this.openRoom(room || null);
  }

  // ── Layout ───────────────────────────────────────────────────

  buildLayout() {
    this.search = el('input', { type: 'search', class: 'side-search', placeholder: 'Search', 'aria-label': 'Search conversations', oninput: () => { this.filter = this.search.value.trim().toLowerCase(); this.renderList(); } });
    this.list = el('nav', { class: 'side-list', 'aria-label': 'Conversations' });
    const me = this.client.userId;
    this.side = el('aside', { class: 'chat-side' }, [
      el('div', { class: 'side-head' }, [
        el('h1', { text: 'Chat' }),
        el('div', { class: 'side-head-actions' }, [
          button('New message', () => this.newDm()),
          el('button', { type: 'button', class: 'icon-btn', title: 'New room', 'aria-label': 'New room', text: '+', onclick: () => this.newRoom() }),
        ]),
      ]),
      this.search,
      this.list,
      el('div', { class: 'side-foot' }, [
        el('span', { class: 'side-me', title: me, text: localpart(me) }),
        el('button', { type: 'button', class: 'link-btn', text: 'Encryption', onclick: () => this.openSecurity() }),
      ]),
    ]);

    this.header = el('header', { class: 'room-head' });
    const noticeHost = el('div', { class: 'notices', hidden: true });
    this.notices = new Notices(noticeHost);
    this.tlBox = el('div', { class: 'timeline', role: 'log', 'aria-live': 'polite', tabindex: '0' });
    this.typing = el('div', { class: 'typing', 'aria-live': 'polite' });
    this.composerHost = el('div', { class: 'composer-host' });
    this.inviteBox = el('div', { class: 'invite-box', hidden: true });
    this.empty = el('div', { class: 'room-empty' }, [el('p', { text: 'Choose a conversation.' })]);
    this.roomPane = el('section', { class: 'chat-room' }, [this.header, noticeHost, this.empty, this.tlBox, this.inviteBox, this.typing, this.composerHost]);
    this.membersPane = el('aside', { class: 'chat-members', hidden: true, 'aria-label': 'Members' });
    this.root.replaceChildren(this.side, this.roomPane, this.membersPane);

    this.timeline = new TimelineView(this, this.tlBox);
    this.composer = new Composer(this, this.composerHost);
    this.tlBox.addEventListener('scroll', () => this.onScroll(), { passive: true });
    document.addEventListener('visibilitychange', () => { if (!document.hidden) this.markRead(); });
    this.tlBox.addEventListener('click', e => {
      const row = e.target.closest('.tl-msg');
      if (!row || e.target.closest('button, a, video, audio')) return;
      if (!matchMedia('(pointer: fine)').matches) {
        this.tlBox.querySelectorAll('.tl-msg.show-actions').forEach(r => r !== row && r.classList.remove('show-actions'));
        row.classList.toggle('show-actions');
      }
    });
  }

  bindClient() {
    const c = this.client;
    c.on('rooms', () => this.queueList());
    c.on('profile', () => this.queueList());
    c.on('timeline', (room, events, toStart) => {
      if (room !== this.current) return;
      this.timeline.render({ prepended: toStart, keepBottom: !toStart && events.some(e => e.sender === c.userId && e.status) });
      if (!toStart && !this.membersPane.hidden && events.some(e => e.type === 'm.room.member')) this.renderMembers();
      if (!toStart) this.markRead();
    });
    c.on('timeline-reset', room => { if (room === this.current) { this.timeline.setRoom(room); this.fillTimeline(); } });
    c.on('event-updated', (room, ev) => {
      if (room !== this.current) return;
      this.timeline.markDirty(ev);
      this.queueRender();
    });
    c.on('typing', room => { if (room === this.current) this.renderTyping(); });
    c.on('members', room => { if (room === this.current && !this.membersPane.hidden) this.renderMembers(); });
    c.on('status', s => { this.root.classList.toggle('offline', s === 'offline'); if (s === 'offline') toast('Reconnecting…'); });
    c.on('error', e => { if (e.status === 401) { clearSession(); location.reload(); } });
    c.on('sync', () => { if (this.current && !this.client.room(this.current.id)) this.openRoom(null); else if (this.current) this.renderHeader(); });
  }

  queueList() {
    if (this.listQueued) return;
    this.listQueued = true;
    requestAnimationFrame(() => { this.listQueued = false; this.renderList(); });
  }

  queueRender() {
    if (this.renderQueued) return;
    this.renderQueued = true;
    requestAnimationFrame(() => { this.renderQueued = false; this.timeline.render(); });
  }

  // ── Room list ────────────────────────────────────────────────

  renderList() {
    const rooms = [...this.client.rooms.values()];
    const match = r => !this.filter || r.name().toLowerCase().includes(this.filter);
    const invites = rooms.filter(r => r.membership === 'invite' && match(r));
    const joined = rooms.filter(r => r.membership === 'join' && !r.isSpace());
    const spaces = rooms.filter(r => r.membership === 'join' && r.isSpace());
    const byActivity = (a, b) => b.lastActive - a.lastActive;
    const dms = joined.filter(r => r.isDirect() && match(r)).sort(byActivity);
    const inSpace = new Set();
    const groups = [];
    for (const space of spaces) {
      const children = [...(space.state.get('m.space.child') || new Map()).entries()]
        .filter(([, ev]) => ev.content && Array.isArray(ev.content.via))
        .map(([id]) => this.client.room(id))
        .filter(r => r && r.membership === 'join' && !r.isSpace() && !r.isDirect());
      children.forEach(r => inSpace.add(r.id));
      const shown = children.filter(match).sort(byActivity);
      if (shown.length || !this.filter) groups.push({ title: space.name(), rooms: shown, space });
    }
    const other = joined.filter(r => !r.isDirect() && !inSpace.has(r.id) && match(r)).sort(byActivity);

    const sections = [];
    if (invites.length) sections.push(this.section('Invites', invites.map(r => this.roomItem(r))));
    for (const g of groups) {
      sections.push(this.section(g.title, g.rooms.map(r => this.roomItem(r)),
        el('button', { type: 'button', class: 'link-btn small', text: 'Browse', onclick: () => this.browseSpace(g.space) })));
    }
    if (dms.length || !this.filter) sections.push(this.section('Direct messages', dms.length ? dms.map(r => this.roomItem(r)) : [el('p', { class: 'side-empty', text: 'No direct messages yet.' })]));
    if (other.length) sections.push(this.section(groups.length ? 'Other rooms' : 'Rooms', other.map(r => this.roomItem(r))));
    this.list.replaceChildren(...sections);
    document.title = this.titleFor();
  }

  titleFor() {
    let n = 0;
    for (const r of this.client.rooms.values()) if (r.membership === 'invite' || r.unread.notifications) n++;
    return `${n ? `(${n}) ` : ''}Chat — mitch.pro`;
  }

  section(title, items, action) {
    return el('section', { class: 'side-section' }, [el('div', { class: 'side-section-head' }, [el('h2', { text: title }), action || null]), ...items]);
  }

  roomItem(room) {
    const last = room.lastMessage();
    let preview = '';
    if (room.membership === 'invite') preview = room.inviter() ? `Invited by ${room.displayName(room.inviter())}` : 'Invite';
    else if (last) {
      if (last.redacted) preview = 'Message deleted';
      else if (last.encrypted && !last.decrypted) preview = 'Encrypted message';
      else {
        const c = last.displayContent();
        const body = c.msgtype === 'm.image' ? 'Image' : c.msgtype === 'm.file' ? 'File' : c.msgtype === 'm.video' ? 'Video' : stripReplyFallback(c.body || '');
        preview = `${last.sender === this.client.userId ? 'You' : room.displayName(last.sender)}: ${body}`;
      }
    }
    const un = room.unread;
    const a = el('a', {
      href: `#/room/${enc(room.id)}`, class: `room-item${room === this.current ? ' active' : ''}${un.notifications ? ' unread' : ''}`,
      'aria-current': room === this.current ? 'page' : false,
    }, [
      avatar(this.api, room.avatar(), room.name(), 34),
      el('span', { class: 'room-item-text' }, [el('span', { class: 'room-item-name', text: room.name() }), preview ? el('span', { class: 'room-item-preview', text: preview.slice(0, 80) }) : null]),
      un.notifications ? el('span', { class: `badge${un.highlights ? ' hl' : ''}`, text: String(un.notifications > 99 ? '99+' : un.notifications) }) : null,
    ]);
    return a;
  }

  // ── Room view ────────────────────────────────────────────────

  async openRoom(room) {
    if (this.current === room && room) return;
    this.current = room;
    this.root.classList.toggle('has-room', !!room);
    this.empty.hidden = !!room;
    this.tlBox.hidden = !room || room.membership !== 'join';
    this.inviteBox.hidden = !room || room.membership !== 'invite';
    this.membersPane.hidden = true;
    this.root.classList.remove('show-members');
    this.typing.replaceChildren();
    this.composer.setRoom(room);
    this.renderHeader();
    this.renderList();
    if (!room) { this.timeline.setRoom(null); return; }
    if (room.membership === 'invite') { this.renderInvite(room); return; }
    this.timeline.setRoom(room);
    this.timeline.render({ keepBottom: true });
    this.composer.focus();
    await this.fillTimeline();
    this.markRead();
  }

  /** Loads older events until the timeline is scrollable or the room's start. */
  async fillTimeline() {
    const room = this.current;
    for (let i = 0; i < 5 && room === this.current && !room.reachedStart; i++) {
      if (this.tlBox.scrollHeight > this.tlBox.clientHeight + 200) break;
      await this.client.paginate(room).catch(() => {});
      this.timeline.render({ prepended: true });
    }
    if (room === this.current) this.timeline.render({ prepended: true });
  }

  onScroll() {
    const room = this.current;
    if (!room || room.reachedStart || room.paginating) return;
    if (this.tlBox.scrollTop < 400) {
      this.client.paginate(room).then(() => this.timeline.render({ prepended: true })).catch(() => {});
    }
    if (this.timeline.atBottom()) this.markRead();
  }

  markRead() {
    const room = this.current;
    if (!room || document.hidden || room.membership !== 'join' || !this.timeline.atBottom()) return;
    this.client.sendReceipt(room);
  }

  renderHeader() {
    const room = this.current;
    if (!room) { this.header.replaceChildren(); this.header.hidden = true; return; }
    this.header.hidden = false;
    const topic = room.topic();
    const actions = [];
    if (room.membership === 'join') {
      actions.push(el('button', { type: 'button', class: 'icon-btn', title: 'Members', 'aria-label': 'Members', text: '👥', onclick: () => this.toggleMembers() }));
      actions.push(el('button', { type: 'button', class: 'icon-btn', title: 'Room settings', 'aria-label': 'Room settings', text: '⋯', onclick: () => this.roomSettings(room) }));
    }
    this.header.replaceChildren(
      el('a', { class: 'icon-btn back', href: '#/', 'aria-label': 'Back to conversations', text: '←' }),
      avatar(this.api, room.avatar(), room.name(), 32),
      el('div', { class: 'room-head-text' }, [
        el('h2', { text: room.name() }),
        el('p', { class: 'room-head-sub', text: [room.isEncrypted() ? 'Encrypted' : 'Not encrypted', topic].filter(Boolean).join(' · ') }),
      ]),
      el('div', { class: 'room-head-actions' }, actions),
    );
  }

  renderTyping() {
    const room = this.current;
    const names = (room && room.typing || []).map(u => room.displayName(u));
    let text = '';
    if (names.length === 1) text = `${names[0]} is typing…`;
    else if (names.length === 2) text = `${names[0]} and ${names[1]} are typing…`;
    else if (names.length > 2) text = 'Several people are typing…';
    this.typing.textContent = text;
  }

  renderInvite(room) {
    const inviter = room.inviter();
    this.inviteBox.replaceChildren(
      avatar(this.api, room.avatar(), room.name(), 64),
      el('h2', { text: room.name() }),
      el('p', { text: inviter ? `${room.displayName(inviter)} invited you.` : 'You were invited.' }),
      el('div', { class: 'dialog-actions center' }, [
        button('Decline', async () => { try { await this.client.leave(room); location.hash = '#/'; } catch (e) { this.error(e); } }),
        button('Join', async () => {
          try {
            await this.client.join(room.id);
            await this.waitForRoom(room.id);
            this.current = null;
            this.openRoom(this.client.room(room.id));
          } catch (e) { this.error(e); }
        }, 'primary'),
      ]),
    );
  }

  // ── Members ──────────────────────────────────────────────────

  toggleMembers() {
    const show = this.membersPane.hidden;
    this.membersPane.hidden = !show;
    this.root.classList.toggle('show-members', show);
    if (show) {
      this.renderMembers();
      this.client.loadMembers(this.current).catch(e => this.error(e));
    }
  }

  renderMembers() {
    const room = this.current;
    if (!room) return;
    const people = room.members(['join', 'invite']).sort((a, b) => room.powerLevel(b) - room.powerLevel(a) || room.displayName(a).localeCompare(room.displayName(b)));
    const items = people.map(uid => {
      const pl = room.powerLevel(uid);
      const role = pl >= 100 ? 'Admin' : pl >= 50 ? 'Moderator' : room.membershipOf(uid) === 'invite' ? 'Invited' : '';
      const name = el('span', { class: 'member-name', text: room.displayName(uid) });
      decorate(uid, name);
      return el('button', { type: 'button', class: 'member', onclick: () => this.showUser(uid) }, [
        avatar(this.api, room.avatarOf(uid), room.displayName(uid), 30), name, role ? el('span', { class: 'member-role', text: role }) : null,
      ]);
    });
    this.membersPane.replaceChildren(
      el('div', { class: 'members-head' }, [
        el('h2', { text: `Members (${people.length})` }),
        el('button', { type: 'button', class: 'icon-btn', 'aria-label': 'Close members', text: '×', onclick: () => this.toggleMembers() }),
      ]),
      room.canSend('m.room.member') || room.powerLevel(this.client.userId) >= ((room.stateContent('m.room.power_levels') || {}).invite ?? 0)
        ? button('Invite', () => this.inviteTo(room)) : null,
      el('div', { class: 'members-list' }, items),
    );
  }

  showUser(userId) {
    const room = this.current;
    const name = room ? room.displayName(userId) : localpart(userId);
    const m = modal(name);
    const nameEl = el('strong', { text: name });
    decorate(userId, nameEl);
    const actions = [];
    if (userId !== this.client.userId) {
      actions.push(button('Message', async () => {
        m.close();
        try {
          const roomId = await this.client.openDm(localpart(userId));
          await this.waitForRoom(roomId);
          location.hash = `#/room/${enc(roomId)}`;
        } catch (e) { this.error(e); }
      }, 'primary'));
    }
    m.body.append(
      el('div', { class: 'user-card' }, [avatar(this.api, room && room.avatarOf(userId), name, 64), el('div', {}, [nameEl, el('p', { class: 'muted', text: userId })])]),
      el('div', { class: 'dialog-actions' }, actions),
    );
    this.devicesFor(userId).then(list => { if (list) m.body.insertBefore(list, m.body.lastChild); });
  }

  /** The person's devices and whether their owner has verified them. */
  async devicesFor(userId) {
    try {
      const devs = await this.client.crypto.machine.getUserDevices(new sdk.UserId(userId), 5);
      const list = devs.devices();
      if (!list.length) return null;
      return el('details', { class: 'device-list' }, [
        el('summary', { text: `${list.length} device${list.length === 1 ? '' : 's'}` }),
        el('ul', {}, list.map(d => el('li', {}, [
          el('span', { text: d.displayName || d.deviceId.toString() }),
          el('span', { class: d.isCrossSignedByOwner() ? 'ok' : 'warn', text: d.isCrossSignedByOwner() ? ' verified by owner' : ' not verified by owner' }),
        ]))),
      ]);
    } catch (_) {
      return null;
    }
  }

  async inviteTo(room) {
    const who = await promptDialog('Invite to room', { label: 'Username', placeholder: 'username', okLabel: 'Invite' });
    if (!who) return;
    const userId = who.startsWith('@') ? who : `@${who.replace(/^@/, '').toLowerCase()}:mitch.pro`;
    try { await this.client.invite(room, userId); toast(`Invited ${userId}`); } catch (e) { this.error(e); }
  }

  // ── Dialogs ──────────────────────────────────────────────────

  async newDm() {
    const who = await promptDialog('New message', { label: 'Username or email', placeholder: 'username', okLabel: 'Open', hint: 'Messages in direct conversations are end-to-end encrypted.' });
    if (!who) return;
    try {
      const roomId = await this.client.openDm(who);
      await this.waitForRoom(roomId);
      location.hash = `#/room/${enc(roomId)}`;
    } catch (e) { this.error(e); }
  }

  newRoom() {
    const m = modal('New room');
    const name = el('input', { type: 'text', required: true, maxlength: 80 });
    const topic = el('input', { type: 'text', maxlength: 300 });
    const encrypted = el('input', { type: 'checkbox', checked: true });
    const spaces = [...this.client.rooms.values()].filter(r => r.membership === 'join' && r.isSpace() && r.canSend('m.space.child'));
    const space = el('select', {}, [el('option', { value: '', text: 'None' }), ...spaces.map(s => el('option', { value: s.id, text: s.name() }))]);
    const err = errorLine();
    m.body.append(el('form', {
      onsubmit: async e => {
        e.preventDefault();
        try {
          const id = await this.client.createRoom({ name: name.value.trim(), topic: topic.value.trim(), encrypted: encrypted.checked, spaceId: space.value || null });
          m.close();
          await this.waitForRoom(id);
          location.hash = `#/room/${enc(id)}`;
        } catch (ex) { err.set(ex.message); }
      },
    }, [
      el('label', { class: 'field' }, [el('span', { text: 'Name' }), name]),
      el('label', { class: 'field' }, [el('span', { text: 'Topic' }), topic]),
      spaces.length ? el('label', { class: 'field' }, [el('span', { text: 'Space' }), space]) : null,
      el('label', { class: 'check' }, [encrypted, el('span', { text: 'End-to-end encryption (can\'t be turned off later)' })]),
      err.node,
      el('div', { class: 'dialog-actions' }, [button('Cancel', () => m.close()), el('button', { type: 'submit', class: 'btn primary', text: 'Create' })]),
    ]));
    name.focus();
  }

  async browseSpace(space) {
    const m = modal(`Rooms in ${space.name()}`, { wide: true });
    const list = el('div', { class: 'browse-list' }, [el('p', { class: 'muted', text: 'Loading…' })]);
    m.body.append(list);
    try {
      const res = await this.api.get(`/_matrix/client/v1/rooms/${enc(space.id)}/hierarchy?max_depth=1&limit=100`);
      const rooms = (res.rooms || []).filter(r => r.room_id !== space.id && r.room_type !== 'm.space');
      list.replaceChildren(...(rooms.length ? rooms.map(r => {
        const joined = this.client.room(r.room_id)?.membership === 'join';
        return el('div', { class: 'browse-item' }, [
          el('div', {}, [el('strong', { text: r.name || r.canonical_alias || 'Unnamed room' }), el('p', { class: 'muted', text: [`${r.num_joined_members || 0} members`, r.topic].filter(Boolean).join(' · ') })]),
          joined ? button('Open', () => { m.close(); location.hash = `#/room/${enc(r.room_id)}`; })
            : button('Join', async () => {
              try { await this.client.join(r.room_id); await this.waitForRoom(r.room_id); m.close(); location.hash = `#/room/${enc(r.room_id)}`; } catch (e) { this.error(e); }
            }, 'primary'),
        ]);
      }) : [el('p', { class: 'muted', text: 'No rooms.' })]));
    } catch (e) {
      list.replaceChildren(el('p', { class: 'form-error', text: e.message }));
    }
  }

  roomSettings(room) {
    const m = modal(room.name());
    const canName = room.canSend('m.room.name');
    const name = el('input', { type: 'text', value: (room.stateContent('m.room.name') || {}).name || '', disabled: !canName, maxlength: 80 });
    const topic = el('input', { type: 'text', value: room.topic(), disabled: !room.canSend('m.room.topic'), maxlength: 300 });
    const err = errorLine();
    const rows = [
      el('label', { class: 'field' }, [el('span', { text: 'Name' }), name]),
      el('label', { class: 'field' }, [el('span', { text: 'Topic' }), topic]),
      el('p', { class: 'muted', text: room.isEncrypted() ? 'End-to-end encryption is on.' : 'Messages here are not end-to-end encrypted.' }),
    ];
    if (!room.isEncrypted() && room.canSend('m.room.encryption')) {
      rows.push(button('Turn on encryption', async () => {
        if (!await confirmDialog('Turn on encryption?', 'Encryption can\'t be turned off later. New messages will only be readable on members\' devices.', 'Turn on')) return;
        try { await this.api.sendState(room.id, 'm.room.encryption', '', { algorithm: 'm.megolm.v1.aes-sha2' }); m.close(); } catch (e) { err.set(e.message); }
      }));
    }
    rows.push(err.node, el('div', { class: 'dialog-actions spread' }, [
      button('Leave room', async () => {
        if (!await confirmDialog('Leave room?', `You'll stop receiving messages from ${room.name()}.`, 'Leave', true)) return;
        try { await this.client.leave(room); m.close(); location.hash = '#/'; } catch (e) { err.set(e.message); }
      }, 'danger'),
      el('span', {}, [button('Cancel', () => m.close()), el('button', { type: 'submit', class: 'btn primary', text: 'Save' })]),
    ]));
    m.body.append(el('form', {
      onsubmit: async e => {
        e.preventDefault();
        try {
          if (canName && name.value.trim() !== ((room.stateContent('m.room.name') || {}).name || '')) await this.api.sendState(room.id, 'm.room.name', '', { name: name.value.trim() });
          if (!topic.disabled && topic.value.trim() !== room.topic()) await this.api.sendState(room.id, 'm.room.topic', '', { topic: topic.value.trim() });
          m.close();
        } catch (ex) { err.set(ex.message); }
      },
    }, rows));
  }

  /** Encryption status for this device: verification, backup, other devices. */
  async openSecurity() {
    const m = modal('Encryption');
    const box = el('div', { class: 'security' }, [el('p', { class: 'muted', text: 'Checking…' })]);
    m.body.append(box);
    const b = this.backup;
    const [verified, key, info, devices, counts] = await Promise.all([
      this.client.crypto.thisDeviceVerified().catch(() => false), b.ssss.defaultKey().catch(() => null), b.serverBackup().catch(() => null),
      this.api.get('devices').then(r => r.devices || []).catch(() => []), this.client.crypto.machine.roomKeyCounts().catch(() => null),
    ]);
    const rows = [
      el('dl', { class: 'kv' }, [
        el('dt', { text: 'This device' }), el('dd', { text: `${this.client.deviceId} · ${verified ? 'verified' : 'not verified'}` }),
        el('dt', { text: 'Backup' }), el('dd', { text: !key ? 'off' : info ? `on (version ${info.version})${b.backupKey ? '' : ', not running on this device'}` : 'secret storage only' }),
        counts ? el('dt', { text: 'Message keys' }) : null, counts ? el('dd', { text: `${counts.total} on this device, ${counts.backedUp} backed up` }) : null,
      ]),
      el('div', { class: 'dialog-actions start' }, [
        !key ? button('Set up backup', () => { m.close(); b.openSetup(); }, 'primary') : null,
        key && (!verified || !b.backupKey) ? button('Enter passphrase or recovery key', () => { m.close(); b.openUnlock(); }, 'primary') : null,
        key && b.backupKey ? button('Restore all from backup', async e => {
          e.target.disabled = true;
          try { const n = await b.restoreAll(); toast(`Restored ${n} message keys.`); } catch (ex) { this.error(ex); }
          e.target.disabled = false;
        }) : null,
        key ? button('Reset backup', () => { m.close(); b.openSetup({ reset: true }); }) : null,
      ]),
      el('h3', { text: 'Your devices' }),
      el('ul', { class: 'device-rows' }, devices.sort((x, y) => (y.last_seen_ts || 0) - (x.last_seen_ts || 0)).map(d => el('li', {}, [
        el('div', {}, [
          el('strong', { text: `${d.display_name || d.device_id}${d.device_id === this.client.deviceId ? ' (this device)' : ''}` }),
          el('p', { class: 'muted', text: [d.device_id, d.last_seen_ts ? `active ${timeAgo(d.last_seen_ts)}` : '', d.last_seen_ip].filter(Boolean).join(' · ') }),
        ]),
        d.device_id !== this.client.deviceId ? button('Sign out', () => this.signOutDevice(d.device_id, m)) : null,
      ]))),
    ];
    box.replaceChildren(...rows);
  }

  /** Deletes one of our devices. Conduit asks for the password via UIA; the site password works. */
  async signOutDevice(deviceId, m) {
    if (!await confirmDialog('Sign out device?', `${deviceId} will be signed out of chat. Encrypted messages only on that device will be lost.`, 'Sign out', true)) return;
    try {
      await this.api.req('DELETE', `devices/${enc(deviceId)}`, {});
    } catch (e) {
      if (!(e instanceof MatrixError && e.status === 401 && e.body.session)) return this.error(e);
      const pw = await promptDialog('Confirm your password', { label: 'mitch.pro password', type: 'password', okLabel: 'Sign out' });
      if (!pw) return;
      try {
        await this.api.req('DELETE', `devices/${enc(deviceId)}`, { auth: { type: 'm.login.password', identifier: { type: 'm.id.user', user: localpart(this.client.userId) }, password: pw, session: e.body.session } });
      } catch (e2) { return this.error(e2); }
    }
    toast('Device signed out.');
    m.close();
    this.openSecurity();
  }

  async deleteEvent(ev) {
    if (!await confirmDialog('Delete message?', 'It will be removed for everyone.', 'Delete', true)) return;
    try { await this.client.redact(this.current, ev); } catch (e) { this.error(e); }
  }

  async fetchEvent(room, eventId) {
    const raw = await this.api.get(`rooms/${enc(room.id)}/event/${enc(eventId)}`);
    const ev = new TimelineEvent(raw);
    if (ev.encrypted) {
      try { const r = await this.client.crypto.decrypt(room.id, raw); ev.type = r.type; ev.content = r.content; ev.decrypted = true; } catch (_) { /* shown as encrypted */ }
    }
    return ev;
  }

  reactionPicker(anchor, ev) {
    const pop = el('div', { class: 'popover reactions-pop', role: 'menu' }, QUICK_REACTIONS.map(k => el('button', {
      type: 'button', role: 'menuitem', text: k, onclick: () => { close(); this.client.react(this.current, ev, k).catch(e => this.error(e)); },
    })));
    const close = this.popover(anchor, pop);
  }

  /** GIF search through the server's GIF proxy; GIFs are sent as images (encrypted in encrypted rooms). */
  gifPicker(anchor) {
    const room = this.current;
    const input = el('input', { type: 'search', placeholder: 'Search GIFs', 'aria-label': 'Search GIFs' });
    const grid = el('div', { class: 'gif-grid' });
    const pop = el('div', { class: 'popover gif-pop' }, [input, grid]);
    const close = this.popover(anchor, pop);
    let seq = 0;
    const load = async q => {
      const my = ++seq;
      grid.replaceChildren(el('p', { class: 'muted', text: 'Loading…' }));
      try {
        const res = await fetch(q ? `/api/matrix/gifs/search?q=${enc(q)}` : '/api/matrix/gifs/trending', { credentials: 'same-origin' });
        const data = await res.json();
        if (my !== seq) return;
        const items = data.results || [];
        grid.replaceChildren(...(items.length ? items.map(item => el('button', {
          type: 'button', class: 'gif', title: item.title || 'GIF',
          onclick: async () => {
            close();
            try {
              const r = await fetch(`/api/matrix/gifs/proxy?url=${enc(item.url)}`, { credentials: 'same-origin' });
              if (!r.ok) throw new Error('Couldn\'t load that GIF.');
              const blob = await r.blob();
              await this.composer.sendFile(room, blob, `${(item.title || 'gif').slice(0, 40)}.gif`, blob.type || 'image/gif');
            } catch (e) { this.error(e); }
          },
        }, [el('img', { src: item.preview || item.url, alt: item.title || 'GIF', loading: 'lazy' })])) : [el('p', { class: 'muted', text: 'No GIFs found.' })]));
      } catch (_) {
        if (my === seq) grid.replaceChildren(el('p', { class: 'form-error', text: 'Couldn\'t load GIFs.' }));
      }
    };
    let t = null;
    input.addEventListener('input', () => { clearTimeout(t); t = setTimeout(() => load(input.value.trim()), 300); });
    load('');
    input.focus();
  }

  /** Shows a popover near an anchor. Returns a close function. */
  popover(anchor, pop) {
    document.querySelectorAll('.popover').forEach(p => p.remove());
    document.body.append(pop);
    const r = anchor.getBoundingClientRect();
    const pw = pop.offsetWidth;
    const ph = pop.offsetHeight;
    pop.style.left = `${Math.max(8, Math.min(window.innerWidth - pw - 8, r.right - pw))}px`;
    pop.style.top = `${r.top - ph - 6 > 8 ? r.top - ph - 6 : r.bottom + 6}px`;
    const close = () => { pop.remove(); document.removeEventListener('pointerdown', outside, true); document.removeEventListener('keydown', esc); };
    const outside = e => { if (!pop.contains(e.target) && e.target !== anchor) close(); };
    const esc = e => { if (e.key === 'Escape') close(); };
    setTimeout(() => { document.addEventListener('pointerdown', outside, true); document.addEventListener('keydown', esc); });
    return close;
  }

  async openImage(content) {
    const m = modal(content.body || 'Image', { wide: true });
    const img = el('img', { class: 'viewer-img', alt: content.body || 'Image' });
    m.body.append(img);
    const u = await mediaUrl(this.client, content);
    if (u) img.src = u;
  }

  error(e) {
    console.warn('[chat]', e);
    toast(e && e.message ? e.message : 'Something went wrong.');
  }
}

const app = new App();
app.start().catch(e => {
  console.error('[chat] startup failed', e);
  app.gate('Chat couldn\'t start. Reload to try again.', button('Reload', () => location.reload(), 'primary'));
});
