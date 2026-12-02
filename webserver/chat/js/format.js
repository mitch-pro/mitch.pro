// Message formatting: outgoing Markdown to Matrix HTML, and incoming HTML to
// safe DOM.
//
// Incoming `formatted_body` is untrusted. It is parsed with DOMParser (an inert
// document: no scripts run, nothing loads) and rebuilt node by node from an
// allowlist of tags and attributes. Nothing from it is ever assigned to
// innerHTML. Links are limited to http(s), mailto and matrix.to; images only
// load from mxc:// URIs through the authenticated media API.

import { el } from './util.js';

const ALLOWED = new Set(['font', 'del', 'h1', 'h2', 'h3', 'h4', 'h5', 'h6', 'blockquote', 'p', 'a', 'ul', 'ol', 'sup', 'sub',
  'li', 'b', 'i', 'u', 'strong', 'em', 's', 'strike', 'code', 'hr', 'br', 'div', 'table', 'thead', 'tbody', 'tr', 'th', 'td',
  'caption', 'pre', 'span', 'img', 'details', 'summary']);
const DROP_WITH_CONTENT = new Set(['mx-reply', 'script', 'style', 'head', 'title', 'iframe', 'object', 'embed', 'template', 'svg', 'math']);
const COLOR = /^#[0-9a-fA-F]{6}$/;
const URL_RE = /\bhttps?:\/\/[^\s<>"']*[^\s<>"'.,;:!?)\]}]/g;

export function safeHref(href) {
  try {
    const u = new URL(href, location.origin);
    if (['http:', 'https:', 'mailto:'].includes(u.protocol)) return u.href;
  } catch (_) { /* not a URL */ }
  return null;
}

/** matrix.to/#/@user:server -> "@user:server" */
export function permalinkTarget(href) {
  const m = /^https:\/\/matrix\.to\/#\/([@#!][^/?]+)/.exec(String(href || ''));
  return m ? decodeURIComponent(m[1]) : null;
}

/**
 * Builds a DocumentFragment from untrusted Matrix HTML. `hooks.image(mxc, alt)`
 * returns an element for inline images; `hooks.pill(id, text)` one for mentions.
 */
export function sanitizeHtml(html, hooks = {}) {
  const doc = new DOMParser().parseFromString(`<!doctype html><body>${html}`, 'text/html');
  const frag = document.createDocumentFragment();
  let depth = 0;
  const walk = (src, dst) => {
    if (++depth > 100) { depth--; return; }
    for (const node of src.childNodes) {
      if (node.nodeType === Node.TEXT_NODE) { dst.append(document.createTextNode(node.nodeValue)); continue; }
      if (node.nodeType !== Node.ELEMENT_NODE) continue;
      const tag = node.tagName.toLowerCase();
      if (DROP_WITH_CONTENT.has(tag)) continue;
      if (!ALLOWED.has(tag)) { walk(node, dst); continue; }
      let out;
      if (tag === 'a') {
        const target = permalinkTarget(node.getAttribute('href'));
        if (target && hooks.pill && (target[0] === '@' || target[0] === '#')) { dst.append(hooks.pill(target, node.textContent)); continue; }
        const href = safeHref(node.getAttribute('href'));
        out = document.createElement(href ? 'a' : 'span');
        if (href) { out.href = href; out.target = '_blank'; out.rel = 'noopener noreferrer nofollow'; }
      } else if (tag === 'img') {
        const src = node.getAttribute('src') || '';
        if (src.startsWith('mxc://') && hooks.image) dst.append(hooks.image(src, node.getAttribute('alt') || '', node.getAttribute('height')));
        else if (node.getAttribute('alt')) dst.append(document.createTextNode(node.getAttribute('alt')));
        continue;
      } else {
        out = document.createElement(tag === 'font' ? 'span' : tag);
      }
      const color = node.getAttribute('data-mx-color') || (tag === 'font' && node.getAttribute('color'));
      const bg = node.getAttribute('data-mx-bg-color');
      if (color && COLOR.test(color)) out.style.color = color;
      if (bg && COLOR.test(bg)) out.style.backgroundColor = bg;
      if (node.hasAttribute('data-mx-spoiler')) { out.className = 'spoiler'; out.tabIndex = 0; out.title = 'Spoiler'; }
      if (tag === 'code') {
        const cls = /^language-[a-z0-9_+-]{1,30}$/i.exec(node.getAttribute('class') || '');
        if (cls) out.className = cls[0];
      }
      if (tag === 'ol') {
        const start = parseInt(node.getAttribute('start'), 10);
        if (Number.isFinite(start)) out.start = start;
      }
      walk(node, out);
      dst.append(out);
    }
    depth--;
  };
  walk(doc.body, frag);
  return frag;
}

/** Plain text with URLs turned into links. */
export function linkify(text) {
  const frag = document.createDocumentFragment();
  let last = 0;
  for (const m of String(text).matchAll(URL_RE)) {
    if (m.index > last) frag.append(document.createTextNode(text.slice(last, m.index)));
    const href = safeHref(m[0]);
    frag.append(href ? el('a', { href, target: '_blank', rel: 'noopener noreferrer nofollow', text: m[0] }) : document.createTextNode(m[0]));
    last = m.index + m[0].length;
  }
  if (last < text.length) frag.append(document.createTextNode(text.slice(last)));
  return frag;
}

/** Removes the "> <@user> quoted" fallback that replies put at the top of `body`. */
export function stripReplyFallback(body) {
  const lines = String(body || '').split('\n');
  let i = 0;
  while (i < lines.length && lines[i].startsWith('> ')) i++;
  if (i > 0 && lines[i] === '') return lines.slice(i + 1).join('\n');
  return body;
}

const esc = s => String(s).replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));

function inline(text) {
  // Inline code first, so its contents are left alone.
  const parts = String(text).split(/(`[^`\n]+`)/g);
  return parts.map(p => {
    if (/^`[^`\n]+`$/.test(p)) return `<code>${esc(p.slice(1, -1))}</code>`;
    let s = esc(p);
    s = s.replace(/\*\*(?=\S)([^*]*?\S)\*\*/g, '<strong>$1</strong>');
    s = s.replace(/(^|[^\w*])\*(?=\S)([^*]*?\S)\*(?!\w)/g, '$1<em>$2</em>');
    s = s.replace(/(^|[^\w])_(?=\S)([^_]*?\S)_(?!\w)/g, '$1<em>$2</em>');
    s = s.replace(/~~(?=\S)([^~]*?\S)~~/g, '<del>$1</del>');
    s = s.replace(/\|\|(?=\S)([^|]*?\S)\|\|/g, '<span data-mx-spoiler>$1</span>');
    s = s.replace(/\[([^\]\n]+)\]\((https?:\/\/[^\s)]+)\)/g, (_, label, url) => `<a href="${url}">${label}</a>`);
    s = s.replace(/(^|[\s(])(https?:\/\/[^\s<]*[^\s<.,;:!?)])/g, (_, pre, url) => `${pre}<a href="${url}">${url}</a>`);
    return s;
  }).join('');
}

/**
 * Small Markdown subset: **bold**, *italic*, ~~strike~~, ||spoiler||, `code`,
 * ``` blocks, > quotes, - lists, links. Returns HTML, or null when the text
 * has no formatting (then only `body` is sent).
 */
export function markdownToHtml(text) {
  const src = String(text).replace(/\r\n/g, '\n');
  const out = [];
  const lines = src.split('\n');
  for (let i = 0; i < lines.length;) {
    const line = lines[i];
    if (/^```/.test(line)) {
      const lang = line.slice(3).trim().replace(/[^a-z0-9_+-]/gi, '');
      const body = [];
      i++;
      while (i < lines.length && !/^```\s*$/.test(lines[i])) body.push(lines[i++]);
      i++;
      out.push(`<pre><code${lang ? ` class="language-${lang}"` : ''}>${esc(body.join('\n'))}</code></pre>`);
      continue;
    }
    if (/^> ?/.test(line)) {
      const q = [];
      while (i < lines.length && /^> ?/.test(lines[i])) q.push(lines[i++].replace(/^> ?/, ''));
      out.push(`<blockquote>${q.map(inline).join('<br>')}</blockquote>`);
      continue;
    }
    if (/^[-*] /.test(line)) {
      const items = [];
      while (i < lines.length && /^[-*] /.test(lines[i])) items.push(lines[i++].slice(2));
      out.push(`<ul>${items.map(t => `<li>${inline(t)}</li>`).join('')}</ul>`);
      continue;
    }
    const para = [];
    while (i < lines.length && !/^```|^> ?|^[-*] /.test(lines[i])) para.push(lines[i++]);
    out.push(para.map(inline).join('<br>'));
  }
  const html = out.join('');
  return html === esc(src).replace(/\n/g, '<br>') ? null : html;
}
