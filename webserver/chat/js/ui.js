// Shared UI pieces: dialogs, notice cards and toasts. Styles in chat.css.

import { el } from './util.js';

/** Opens a dialog. Returns { body, close, onClose }. */
export function modal(title, { dismissible = true, wide = false } = {}) {
  const dialog = el('dialog', { class: `chat-dialog${wide ? ' wide' : ''}`, 'aria-label': title });
  const body = el('div', { class: 'chat-dialog-body' });
  const head = el('div', { class: 'chat-dialog-head' }, [el('h2', { text: title })]);
  const closers = [];
  const close = () => {
    if (!dialog.isConnected) return;
    dialog.close();
    dialog.remove();
    closers.forEach(fn => fn());
  };
  if (dismissible) head.append(el('button', { type: 'button', class: 'icon-btn', 'aria-label': 'Close', text: '×', onclick: close }));
  dialog.append(head, body);
  dialog.addEventListener('cancel', e => { e.preventDefault(); if (dismissible) close(); });
  document.body.append(dialog);
  dialog.showModal();
  return { dialog, body, close, onClose: fn => closers.push(fn) };
}

export function button(label, onclick, kind) {
  return el('button', { type: 'button', class: `btn ${kind || 'secondary'}`, text: label, onclick });
}

export function errorLine() {
  const p = el('p', { class: 'form-error', role: 'alert', hidden: true });
  return {
    node: p,
    set(text) { p.textContent = text || ''; p.hidden = !text; },
  };
}

/** Asks for confirmation. Resolves true/false. */
export function confirmDialog(title, text, okLabel = 'OK', danger = false) {
  return new Promise(resolve => {
    const m = modal(title);
    let done = false;
    const finish = v => { if (done) return; done = true; m.close(); resolve(v); };
    m.onClose(() => finish(false));
    m.body.append(
      el('p', { text }),
      el('div', { class: 'dialog-actions' }, [button('Cancel', () => finish(false)), button(okLabel, () => finish(true), danger ? 'danger' : 'primary')]),
    );
  });
}

/** A text prompt. Resolves the entered value, or null. */
export function promptDialog(title, { label, placeholder = '', value = '', okLabel = 'OK', type = 'text', hint } = {}) {
  return new Promise(resolve => {
    const m = modal(title);
    let done = false;
    const input = el('input', { type, placeholder, value, autocomplete: 'off', spellcheck: 'false' });
    const finish = v => { if (done) return; done = true; m.close(); resolve(v); };
    m.onClose(() => finish(null));
    const form = el('form', { onsubmit: e => { e.preventDefault(); if (input.value.trim()) finish(input.value.trim()); } }, [
      el('label', { class: 'field' }, [label ? el('span', { text: label }) : null, input]),
      hint ? el('p', { class: 'field-hint', text: hint }) : null,
      el('div', { class: 'dialog-actions' }, [button('Cancel', () => finish(null)), el('button', { type: 'submit', class: 'btn primary', text: okLabel })]),
    ]);
    m.body.append(form);
    input.focus();
  });
}

let toastHost = null;
export function toast(text, ms = 4000) {
  if (!toastHost) { toastHost = el('div', { class: 'chat-toasts', role: 'status', 'aria-live': 'polite' }); document.body.append(toastHost); }
  const t = el('div', { class: 'chat-toast', text });
  toastHost.append(t);
  setTimeout(() => t.remove(), ms);
}

/**
 * Notice cards above the timeline (backup state, transfer requests). A card
 * with an `id` replaces an earlier card with the same id.
 */
export class Notices {
  constructor(host) { this.host = host; this.cards = new Map(); }

  show(id, children, { dismiss } = {}) {
    let card = this.cards.get(id);
    if (!card) {
      card = el('div', { class: 'notice-card', role: 'status' });
      this.cards.set(id, card);
      this.host.append(card);
    }
    card.replaceChildren(...[].concat(children).filter(Boolean));
    if (dismiss) card.append(el('button', { type: 'button', class: 'icon-btn notice-x', 'aria-label': 'Dismiss', text: '×', onclick: () => { this.hide(id); dismiss(); } }));
    this.host.hidden = false;
    return { set: c => this.show(id, c, { dismiss }), close: () => this.hide(id) };
  }

  hide(id) {
    const card = this.cards.get(id);
    if (card) { card.remove(); this.cards.delete(id); }
    if (!this.cards.size) this.host.hidden = true;
  }

  has(id) { return this.cards.has(id); }
}
