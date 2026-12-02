// Message composer: text with Markdown, replies, edits, attachments (pasted,
// dropped or picked; encrypted in the browser for encrypted rooms), GIFs and
// typing notifications.

import { el, formatBytes } from './util.js';
import { markdownToHtml, stripReplyFallback } from './format.js';
import { toast } from './ui.js';

const MAX_UPLOAD = 20 * 1000 * 1000; // conduit.toml max_request_size

export class Composer {
  constructor(app, host) {
    this.app = app;
    this.client = app.client;
    this.room = null;
    this.mode = null; // { kind: 'reply' | 'edit', ev }
    this.typingSent = 0;
    this.typingTimer = null;
    this.drafts = new Map();

    this.bar = el('div', { class: 'composer-bar', hidden: true });
    this.input = el('textarea', { class: 'composer-input', rows: 1, placeholder: 'Message', 'aria-label': 'Message', enterkeyhint: 'send' });
    this.fileInput = el('input', { type: 'file', multiple: true, hidden: true, onchange: () => { this.sendFiles([...this.fileInput.files]); this.fileInput.value = ''; } });
    this.sendBtn = el('button', { type: 'submit', class: 'composer-send', 'aria-label': 'Send', title: 'Send', text: '➤' });
    this.form = el('form', { class: 'composer', onsubmit: e => { e.preventDefault(); this.submit(); } }, [
      el('button', { type: 'button', class: 'composer-tool', title: 'Attach a file', 'aria-label': 'Attach a file', text: '+', onclick: () => this.fileInput.click() }),
      el('button', { type: 'button', class: 'composer-tool gif', title: 'GIFs', 'aria-label': 'GIFs', text: 'GIF', onclick: e => this.app.gifPicker(e.currentTarget) }),
      this.input, this.fileInput, this.sendBtn,
    ]);
    this.readOnly = el('p', { class: 'composer-readonly', hidden: true, text: 'You can\'t send messages in this room.' });
    host.append(this.bar, this.form, this.readOnly);

    this.input.addEventListener('keydown', e => this.onKey(e));
    this.input.addEventListener('input', () => { this.autosize(); this.onTyping(); });
    this.input.addEventListener('paste', e => {
      const files = [...(e.clipboardData && e.clipboardData.files) || []];
      if (files.length) { e.preventDefault(); this.sendFiles(files); }
    });
    host.closest('.chat-room').addEventListener('dragover', e => { if (e.dataTransfer && [...e.dataTransfer.types].includes('Files')) e.preventDefault(); });
    host.closest('.chat-room').addEventListener('drop', e => {
      const files = [...(e.dataTransfer && e.dataTransfer.files) || []];
      if (files.length) { e.preventDefault(); this.sendFiles(files); }
    });
  }

  setRoom(room) {
    if (this.room) this.drafts.set(this.room.id, this.input.value);
    this.stopTyping();
    this.room = room;
    this.cancelMode();
    this.input.value = (room && this.drafts.get(room.id)) || '';
    this.autosize();
    const canSend = room && room.membership === 'join' && room.canSend();
    this.form.hidden = !canSend;
    this.readOnly.hidden = !!canSend || !room || room.membership !== 'join';
  }

  focus() { if (matchMedia('(pointer: fine)').matches) this.input.focus(); }

  autosize() {
    this.input.style.height = 'auto';
    this.input.style.height = `${Math.min(this.input.scrollHeight, 200)}px`;
  }

  onKey(e) {
    if (e.key === 'Enter' && !e.shiftKey && !e.isComposing && matchMedia('(pointer: fine)').matches) {
      e.preventDefault();
      this.submit();
    } else if (e.key === 'Escape' && this.mode) {
      this.cancelMode();
    } else if (e.key === 'ArrowUp' && !this.input.value && !this.mode) {
      const mine = [...this.room.timeline].reverse().find(ev => ev.sender === this.client.userId && !ev.redacted && !ev.isState()
        && ev.type === 'm.room.message' && !ev.status && (ev.displayContent().msgtype === 'm.text'));
      if (mine) { e.preventDefault(); this.edit(mine); }
    }
  }

  onTyping() {
    if (!this.room) return;
    const now = Date.now();
    if (now - this.typingSent > 4000 && this.input.value) {
      this.typingSent = now;
      this.client.setTyping(this.room, true);
    }
    clearTimeout(this.typingTimer);
    this.typingTimer = setTimeout(() => this.stopTyping(), 5000);
  }

  stopTyping() {
    clearTimeout(this.typingTimer);
    if (this.typingSent && this.room) this.client.setTyping(this.room, false);
    this.typingSent = 0;
  }

  // ── Reply / edit ─────────────────────────────────────────────

  reply(ev) {
    this.mode = { kind: 'reply', ev };
    const c = ev.displayContent();
    this.showBar(`Replying to ${this.room.displayName(ev.sender)}`, stripReplyFallback(c.body || '').slice(0, 120));
    this.input.focus();
  }

  edit(ev) {
    this.mode = { kind: 'edit', ev };
    this.input.value = ev.displayContent().body || '';
    this.autosize();
    this.showBar('Editing message', '');
    this.input.focus();
  }

  showBar(title, snippet) {
    this.bar.replaceChildren(
      el('div', {}, [el('strong', { text: title }), snippet ? el('span', { class: 'muted', text: ` ${snippet}` }) : null]),
      el('button', { type: 'button', class: 'icon-btn', 'aria-label': 'Cancel', text: '×', onclick: () => this.cancelMode() }),
    );
    this.bar.hidden = false;
  }

  cancelMode() {
    if (this.mode && this.mode.kind === 'edit') this.input.value = '';
    this.mode = null;
    this.bar.hidden = true;
    this.autosize();
  }

  // ── Sending ──────────────────────────────────────────────────

  textContent(text) {
    let msgtype = 'm.text';
    if (text.startsWith('/me ')) { msgtype = 'm.emote'; text = text.slice(4); }
    if (text.startsWith('/shrug')) text = `${text.slice(6).trim()} ¯\\_(ツ)_/¯`.trim();
    const content = { msgtype, body: text };
    const html = markdownToHtml(text);
    if (html) { content.format = 'org.matrix.custom.html'; content.formatted_body = html; }
    return content;
  }

  async submit() {
    const room = this.room;
    const text = this.input.value.trim();
    if (!room || !text) return;
    const mode = this.mode;
    this.input.value = '';
    this.mode = null;
    this.bar.hidden = true;
    this.autosize();
    this.stopTyping();
    this.drafts.delete(room.id);
    let content = this.textContent(text);
    if (mode && mode.kind === 'edit') {
      const ev = mode.ev;
      content = {
        msgtype: content.msgtype,
        body: `* ${content.body}`,
        'm.new_content': content,
        'm.relates_to': { rel_type: 'm.replace', event_id: ev.id },
      };
    } else if (mode && mode.kind === 'reply') {
      content['m.relates_to'] = { 'm.in_reply_to': { event_id: mode.ev.id } };
      if (mode.ev.sender !== this.client.userId) content['m.mentions'] = { user_ids: [mode.ev.sender] };
    }
    this.app.timeline.render({ keepBottom: true });
    await this.client.send(room, 'm.room.message', content);
  }

  /** Uploads and sends files, encrypting them first in encrypted rooms. */
  async sendFiles(files) {
    const room = this.room;
    if (!room) return;
    for (const file of files) {
      if (file.size > MAX_UPLOAD) { toast(`${file.name} is too large (limit ${formatBytes(MAX_UPLOAD)}).`); continue; }
      try {
        await this.sendFile(room, file, file.name, file.type);
      } catch (e) {
        console.warn('[chat] upload failed', e);
        toast(`Couldn't send ${file.name}.`);
      }
    }
  }

  async sendFile(room, blob, name, type) {
    const mime = type || 'application/octet-stream';
    const info = { mimetype: mime, size: blob.size };
    let msgtype = 'm.file';
    if (mime.startsWith('image/')) {
      msgtype = 'm.image';
      try {
        const bmp = await createImageBitmap(blob);
        info.w = bmp.width; info.h = bmp.height;
        bmp.close();
      } catch (_) { /* dimensions are optional */ }
    } else if (mime.startsWith('video/')) msgtype = 'm.video';
    else if (mime.startsWith('audio/')) msgtype = 'm.audio';

    const label = toastProgress(`Sending ${name}…`);
    try {
      const content = { msgtype, body: name, info };
      if (room.isEncrypted()) {
        const { data, info: file } = this.client.crypto.encryptAttachment(new Uint8Array(await blob.arrayBuffer()));
        const mxc = await this.client.api.upload(new Blob([data]), 'encrypted', 'application/octet-stream');
        content.file = { ...file, url: mxc };
      } else {
        content.url = await this.client.api.upload(blob, name, mime);
      }
      if (this.mode && this.mode.kind === 'reply') {
        content['m.relates_to'] = { 'm.in_reply_to': { event_id: this.mode.ev.id } };
        this.cancelMode();
      }
      await this.client.send(room, 'm.room.message', content);
    } finally {
      label.remove();
    }
  }
}

function toastProgress(text) {
  const host = document.querySelector('.chat-toasts') || document.body.appendChild(el('div', { class: 'chat-toasts', role: 'status', 'aria-live': 'polite' }));
  const t = el('div', { class: 'chat-toast', text });
  host.append(t);
  return t;
}
