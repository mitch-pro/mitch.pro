// Renders a room's timeline: message rows, state-change lines, day dividers,
// replies, reactions, media (decrypted in the browser for encrypted rooms) and
// the per-message actions. Rows are cached per event and only rebuilt when the
// event changes, so images and scroll position survive updates.

import { el, formatTime, formatDay, isSameDay, initial, formatBytes, safeMime } from './util.js';
import { sanitizeHtml, linkify, stripReplyFallback } from './format.js';
import { isVisible } from './rooms.js';
import { decorate } from './cosmetics.js';

const GROUP_MS = 5 * 60 * 1000;
export const QUICK_REACTIONS = ['👍', '❤️', '😂', '😮', '😢', '🎉', '🔥', '👀'];

/** Avatar circle: image from mxc when there is one, else the initial. */
export function avatar(api, mxc, name, size = 36) {
  const node = el('span', { class: 'avatar', style: `--s:${size}px`, 'aria-hidden': 'true', text: initial(name) });
  if (mxc) {
    api.media(mxc, size * 2, size * 2).then(url => {
      if (!url) return;
      node.textContent = '';
      node.style.backgroundImage = `url("${url}")`;
    });
  }
  return node;
}

/** Fetches (and decrypts, for `file`) a message's media. Returns a blob: URL. */
const decryptedCache = new Map();
export function mediaUrl(client, content, thumb) {
  const api = client.api;
  if (content.file && content.file.url) {
    const file = content.file;
    if (!decryptedCache.has(file.url)) {
      decryptedCache.set(file.url, (async () => {
        const blob = await api.mediaBlob(file.url);
        if (!blob) return null;
        const clear = client.crypto.decryptAttachment(new Uint8Array(await blob.arrayBuffer()), file);
        const type = (content.info && content.info.mimetype) || 'application/octet-stream';
        return URL.createObjectURL(new Blob([clear], { type: safeMime(type) }));
      })().catch(e => { console.warn('[chat] attachment decrypt failed', e); return null; }));
    }
    return decryptedCache.get(file.url);
  }
  if (content.url) return thumb ? api.media(content.url, thumb, thumb) : api.media(content.url);
  return Promise.resolve(null);
}


export class TimelineView {
  constructor(app, container) {
    this.app = app;
    this.client = app.client;
    this.container = container;
    this.rows = new WeakMap(); // TimelineEvent -> { node, key }
    this.dividers = new Map();
    this.dirty = new WeakSet();
    this.room = null;
  }

  setRoom(room) {
    this.room = room;
    this.rows = new WeakMap();
    this.dividers = new Map();
    this.container.replaceChildren();
  }

  markDirty(ev) { this.dirty.add(ev); }

  atBottom() {
    const c = this.container;
    return c.scrollHeight - c.scrollTop - c.clientHeight < 40;
  }

  scrollToBottom() { this.container.scrollTop = this.container.scrollHeight; }

  /** Rebuilds the row list, reusing unchanged rows. */
  render({ keepBottom = false, prepended = false } = {}) {
    const room = this.room;
    if (!room) return;
    const c = this.container;
    const stick = keepBottom || this.atBottom();
    const fromBottom = c.scrollHeight - c.scrollTop;
    const nodes = [];
    if (room.reachedStart) nodes.push(this.startNode());
    else nodes.push(el('div', { class: 'tl-loading', text: room.paginating ? 'Loading…' : '' }));
    let prev = null;
    for (const ev of room.timeline) {
      if (!isVisible(ev)) continue;
      if (!prev || !isSameDay(prev.ts, ev.ts)) nodes.push(this.divider(ev.ts));
      const grouped = !!(prev && !prev.isState() && !ev.isState() && prev.sender === ev.sender && ev.ts - prev.ts < GROUP_MS && isSameDay(prev.ts, ev.ts));
      const key = `${grouped}|${ev.id}`;
      let row = this.rows.get(ev);
      if (!row || row.key !== key || this.dirty.has(ev)) {
        row = { node: this.renderRow(ev, grouped), key };
        this.rows.set(ev, row);
        this.dirty.delete(ev);
      }
      nodes.push(row.node);
      prev = ev;
    }
    c.replaceChildren(...nodes);
    if (stick) this.scrollToBottom();
    else if (prepended) c.scrollTop = c.scrollHeight - fromBottom;
  }

  startNode() {
    const room = this.room;
    return el('div', { class: 'tl-start' }, [
      el('h3', { text: room.name() }),
      el('p', { text: room.isEncrypted() ? 'Messages in this room are end-to-end encrypted.' : 'Messages in this room are not encrypted.' }),
    ]);
  }

  divider(ts) {
    const key = new Date(ts).toDateString();
    if (!this.dividers.has(key)) this.dividers.set(key, el('div', { class: 'tl-day', role: 'separator' }, [el('span', { text: formatDay(ts) })]));
    return this.dividers.get(key);
  }

  // ── Rows ─────────────────────────────────────────────────────

  renderRow(ev, grouped) {
    if (ev.isState()) return el('div', { class: 'tl-state', dataset: { eventId: ev.id } }, [el('span', { text: this.stateText(ev) }), el('time', { text: formatTime(ev.ts) })]);
    const room = this.room;
    const api = this.client.api;
    const name = room.displayName(ev.sender);
    const row = el('div', { class: `tl-msg${grouped ? ' grouped' : ''}${ev.status ? ` ${ev.status}` : ''}${ev.sender === this.client.userId ? ' mine' : ''}`, dataset: { eventId: ev.id } });
    const gutter = el('div', { class: 'tl-gutter' }, grouped
      ? [el('time', { class: 'tl-time-hover', text: formatTime(ev.ts), title: new Date(ev.ts).toLocaleString() })]
      : [avatar(api, room.avatarOf(ev.sender), name, 36)]);
    const main = el('div', { class: 'tl-main' });
    if (!grouped) {
      const nameEl = el('button', { type: 'button', class: 'tl-name', text: name, title: ev.sender, onclick: () => this.app.showUser(ev.sender) });
      decorate(ev.sender, nameEl, row);
      main.append(el('div', { class: 'tl-head' }, [nameEl, el('time', { text: formatTime(ev.ts), title: new Date(ev.ts).toLocaleString() })]));
    }
    const replyId = !ev.redacted && ev.replyTo();
    if (replyId) main.append(this.replyQuote(replyId));
    main.append(this.body(ev));
    if (ev.reactions.size) main.append(this.reactionBar(ev));
    if (ev.status === 'failed') {
      main.append(el('div', { class: 'tl-failed' }, [
        el('span', { text: 'Not sent.' }),
        el('button', { type: 'button', class: 'link-btn', text: 'Retry', onclick: () => this.client.retry(room, ev) }),
        el('button', { type: 'button', class: 'link-btn', text: 'Delete', onclick: () => this.client.discard(room, ev) }),
      ]));
    }
    row.append(gutter, main);
    // Matches Element's red shield: the sending device isn't verified by its owner, or similar.
    if (ev.shield && ev.shield.red) row.append(el('span', { class: 'tl-shield', role: 'img', 'aria-label': ev.shield.message || 'Unverified sender', title: ev.shield.message || 'Unverified sender', text: '⚠' }));
    if (!ev.redacted && !ev.status && !(ev.encrypted && !ev.decrypted)) row.append(this.actions(ev));
    return row;
  }

  body(ev) {
    if (ev.redacted) return el('div', { class: 'tl-body muted', text: 'Message deleted' });
    if (ev.encrypted && !ev.decrypted) {
      const text = ev.decryptError
        ? (ev.decryptError.withheld ? 'The sender didn\'t share this message with this device.' : 'Waiting for the key to this message.')
        : 'Decrypting…';
      return el('div', { class: 'tl-body muted utd', text });
    }
    const content = ev.displayContent();
    const type = ev.type === 'm.sticker' ? 'm.sticker' : content.msgtype;
    const box = el('div', { class: 'tl-body' });
    switch (type) {
      case 'm.image':
      case 'm.sticker':
        box.append(this.image(ev, content));
        break;
      case 'm.video':
        box.append(this.video(content));
        break;
      case 'm.audio':
        box.append(this.audio(content));
        break;
      case 'm.file':
        box.append(this.fileCard(content));
        break;
      default:
        box.append(this.text(ev, content, type));
    }
    if (ev.edit) box.append(el('span', { class: 'tl-edited', text: ' (edited)' }));
    return box;
  }

  text(ev, content, type) {
    const wrap = el('div', { class: `tl-text${type === 'm.notice' ? ' notice' : ''}${type === 'm.emote' ? ' emote' : ''}` });
    if (type === 'm.emote') wrap.append(el('span', { text: `* ${this.room.displayName(ev.sender)} ` }));
    const hasReply = !!ev.replyTo();
    if (content.format === 'org.matrix.custom.html' && typeof content.formatted_body === 'string') {
      wrap.append(sanitizeHtml(content.formatted_body, {
        image: (mxc, alt, h) => {
          const img = el('img', { class: 'inline-emoji', alt, title: alt, style: h && Number(h) < 64 ? `height:${Number(h)}px` : '' });
          this.client.api.media(mxc).then(u => { if (u) img.src = u; });
          return img;
        },
        pill: (id, text) => el('button', { type: 'button', class: `pill${id === this.client.userId ? ' me' : ''}`, text: text || id, onclick: () => id[0] === '@' && this.app.showUser(id) }),
      }));
    } else {
      const body = hasReply ? stripReplyFallback(content.body) : content.body;
      wrap.append(linkify(String(body == null ? '' : body)));
    }
    if (/^\s*(\p{Extended_Pictographic}\s*){1,5}$/u.test(String(content.body || '')) && !content.formatted_body) wrap.classList.add('jumbo');
    return wrap;
  }

  image(ev, content) {
    const info = content.info || {};
    const w = Number(info.w) || 0;
    const h = Number(info.h) || 0;
    const max = ev.type === 'm.sticker' ? 180 : 320;
    const scale = w && h ? Math.min(1, max / Math.max(w, h)) : 1;
    const img = el('img', { alt: content.body || 'Image', loading: 'lazy', class: ev.type === 'm.sticker' ? 'tl-sticker' : 'tl-image' });
    if (w && h) { img.width = Math.round(w * scale); img.height = Math.round(h * scale); }
    const animated = /gif|webp/i.test(info.mimetype || '');
    mediaUrl(this.client, content, content.file || animated ? null : 640).then(u => {
      if (u) img.src = u; else img.replaceWith(el('span', { class: 'muted', text: 'Image unavailable' }));
    });
    if (ev.type === 'm.sticker') return img;
    return el('button', { type: 'button', class: 'tl-media-btn', 'aria-label': `Open ${content.body || 'image'}`, onclick: () => this.app.openImage(content) }, [img]);
  }

  video(content) {
    const box = el('div', { class: 'tl-video' });
    const play = el('button', { type: 'button', class: 'btn secondary', text: `Play video${content.info && content.info.size ? ` (${formatBytes(content.info.size)})` : ''}` });
    play.onclick = async () => {
      play.disabled = true;
      play.textContent = 'Loading…';
      const u = await mediaUrl(this.client, content);
      if (!u) { play.textContent = 'Video unavailable'; return; }
      box.replaceChildren(el('video', { src: u, controls: true, autoplay: true, playsinline: true }));
    };
    box.append(play);
    return box;
  }

  audio(content) {
    const box = el('div', { class: 'tl-audio' });
    mediaUrl(this.client, content).then(u => box.replaceChildren(u ? el('audio', { src: u, controls: true, preload: 'metadata' }) : el('span', { class: 'muted', text: 'Audio unavailable' })));
    return box;
  }

  fileCard(content) {
    const name = String(content.body || 'file');
    const size = content.info && content.info.size;
    const dl = el('button', { type: 'button', class: 'btn secondary', text: 'Download' });
    dl.onclick = async () => {
      dl.disabled = true;
      const u = await mediaUrl(this.client, content);
      dl.disabled = false;
      if (!u) { dl.textContent = 'Unavailable'; return; }
      const a = el('a', { href: u, download: name });
      document.body.append(a);
      a.click();
      a.remove();
    };
    return el('div', { class: 'tl-file' }, [el('span', { class: 'tl-file-icon', 'aria-hidden': 'true', text: '📄' }),
      el('div', { class: 'tl-file-meta' }, [el('strong', { text: name }), size ? el('span', { text: formatBytes(size) }) : null]), dl]);
  }

  replyQuote(eventId) {
    const room = this.room;
    const target = room.byId.get(eventId);
    const quote = el('button', { type: 'button', class: 'tl-reply', onclick: () => this.jumpTo(eventId) });
    const fill = t => {
      if (!t) { quote.replaceChildren(el('span', { class: 'muted', text: 'In reply to an earlier message' })); return; }
      const c = t.displayContent();
      let snippet = t.redacted ? 'Message deleted' : (t.encrypted && !t.decrypted) ? 'Encrypted message' : stripReplyFallback(c.body || '');
      if (c.msgtype === 'm.image') snippet = 'Image';
      quote.replaceChildren(el('strong', { text: room.displayName(t.sender) }), el('span', { text: ` ${String(snippet).slice(0, 140)}` }));
    };
    fill(target);
    if (!target) this.app.fetchEvent(room, eventId).then(fill).catch(() => {});
    return quote;
  }

  jumpTo(eventId) {
    const row = this.container.querySelector(`[data-event-id="${CSS.escape(eventId)}"]`);
    if (!row) return;
    row.scrollIntoView({ block: 'center', behavior: 'smooth' });
    row.classList.add('flash');
    setTimeout(() => row.classList.remove('flash'), 1500);
  }

  reactionBar(ev) {
    const room = this.room;
    const bar = el('div', { class: 'tl-reactions' });
    for (const [key, senders] of ev.reactions) {
      const mine = [...senders.values()].includes(this.client.userId);
      const who = [...new Set(senders.values())].map(u => room.displayName(u)).join(', ');
      bar.append(el('button', {
        type: 'button', class: `reaction${mine ? ' mine' : ''}`, title: who, 'aria-pressed': String(mine),
        onclick: () => this.client.react(room, ev, key).catch(e => this.app.error(e)),
      }, [el('span', { text: key }), el('span', { class: 'count', text: String(new Set(senders.values()).size) })]));
    }
    return bar;
  }

  actions(ev) {
    const room = this.room;
    const mine = ev.sender === this.client.userId;
    const content = ev.displayContent();
    const items = [
      el('button', { type: 'button', class: 'act', title: 'React', 'aria-label': 'React', text: '☺', onclick: e => this.app.reactionPicker(e.currentTarget, ev) }),
      el('button', { type: 'button', class: 'act', title: 'Reply', 'aria-label': 'Reply', text: '↩', onclick: () => this.app.composer.reply(ev) }),
    ];
    if (mine && (content.msgtype === 'm.text' || content.msgtype === 'm.emote')) {
      items.push(el('button', { type: 'button', class: 'act', title: 'Edit', 'aria-label': 'Edit', text: '✎', onclick: () => this.app.composer.edit(ev) }));
    }
    if (mine || room.canRedactOthers()) {
      items.push(el('button', { type: 'button', class: 'act', title: 'Delete', 'aria-label': 'Delete', text: '🗑', onclick: () => this.app.deleteEvent(ev) }));
    }
    return el('div', { class: 'tl-actions' }, items);
  }

  stateText(ev) {
    const room = this.room;
    const who = room.displayName(ev.sender);
    const c = ev.content || {};
    const prev = (ev.raw.unsigned && ev.raw.unsigned.prev_content) || {};
    switch (ev.type) {
      case 'm.room.member': {
        const target = c.displayname || room.displayName(ev.stateKey);
        if (c.membership === 'join' && prev.membership === 'join') {
          if (c.displayname !== prev.displayname) return `${prev.displayname || ev.stateKey} is now ${c.displayname || ev.stateKey}`;
          return `${target} changed their profile picture`;
        }
        if (c.membership === 'join') return `${target} joined`;
        if (c.membership === 'invite') return `${who} invited ${target}`;
        if (c.membership === 'leave') {
          if (ev.sender !== ev.stateKey) return prev.membership === 'invite' ? `${who} withdrew ${target}'s invite` : `${who} removed ${target}`;
          return prev.membership === 'invite' ? `${target} declined the invite` : `${target} left`;
        }
        if (c.membership === 'ban') return `${who} banned ${target}`;
        return `${target} membership changed`;
      }
      case 'm.room.name': return c.name ? `${who} renamed the room to ${c.name}` : `${who} removed the room name`;
      case 'm.room.topic': return c.topic ? `${who} changed the topic to ${c.topic}` : `${who} removed the topic`;
      case 'm.room.avatar': return `${who} changed the room picture`;
      case 'm.room.encryption': return `${who} turned on end-to-end encryption`;
      case 'm.room.create': return `${who} created the room`;
      case 'm.room.tombstone': return 'This room was replaced by a new one';
      default: return `${who} updated the room`;
    }
  }
}
