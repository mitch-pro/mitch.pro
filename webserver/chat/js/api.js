// Thin client for the Matrix client-server API. The homeserver is always this
// site's own origin (the server proxies /_matrix/ to Conduit), so every path
// here is same-origin and the access token goes in the Authorization header.

import { sleep, safeMime } from './util.js';

export class MatrixError extends Error {
  constructor(status, body) {
    super((body && body.error) || `Request failed (${status})`);
    this.status = status;
    this.errcode = body && body.errcode;
    this.body = body || {};
  }
}

const enc = encodeURIComponent;

export class Api {
  constructor(token) {
    this.token = token;
    this.mediaCache = new Map(); // "mxc|w|h" -> Promise<objectURL>
    this.onUnauthorized = null;
  }

  /**
   * JSON request. Retries 429s (honouring retry_after_ms) and network errors
   * a few times. `opts.signal` aborts; `opts.raw` returns the Response.
   */
  async req(method, path, body, opts = {}) {
    const url = path.startsWith('/') ? path : `/_matrix/client/v3/${path}`;
    let attempt = 0;
    for (;;) {
      let res;
      try {
        res = await fetch(url, {
          method,
          headers: {
            Authorization: `Bearer ${this.token}`,
            ...(body !== undefined && !(body instanceof Blob) ? { 'Content-Type': 'application/json' } : {}),
            ...(opts.headers || {}),
          },
          body: body === undefined ? undefined : body instanceof Blob ? body : typeof body === 'string' ? body : JSON.stringify(body),
          signal: opts.signal,
          cache: 'no-store',
          credentials: 'same-origin',
        });
      } catch (e) {
        if (e.name === 'AbortError' || attempt >= (opts.retries ?? 3)) throw e;
        await sleep(Math.min(1000 * 2 ** attempt++, 8000));
        continue;
      }
      if (opts.raw && res.ok) return res;
      const data = await res.json().catch(() => ({}));
      if (res.ok) return data;
      if (res.status === 429 && attempt < 5) {
        await sleep(Math.min(Number(data.retry_after_ms) || 1000 * 2 ** attempt, 15000));
        attempt++;
        continue;
      }
      if (res.status === 401 && data.errcode === 'M_UNKNOWN_TOKEN' && this.onUnauthorized) this.onUnauthorized();
      throw new MatrixError(res.status, data);
    }
  }

  get(path, opts) { return this.req('GET', path, undefined, opts); }
  post(path, body, opts) { return this.req('POST', path, body ?? {}, opts); }
  put(path, body, opts) { return this.req('PUT', path, body ?? {}, opts); }

  txn() { return `m${Date.now()}.${Math.random().toString(36).slice(2, 8)}`; }

  sendEvent(roomId, type, content, txnId = this.txn()) {
    return this.put(`rooms/${enc(roomId)}/send/${enc(type)}/${enc(txnId)}`, content);
  }

  redact(roomId, eventId, reason) {
    return this.put(`rooms/${enc(roomId)}/redact/${enc(eventId)}/${enc(this.txn())}`, reason ? { reason } : {});
  }

  sendState(roomId, type, stateKey, content) {
    return this.put(`rooms/${enc(roomId)}/state/${enc(type)}/${enc(stateKey)}`, content);
  }

  accountData(userId, type) {
    return this.get(`user/${enc(userId)}/account_data/${enc(type)}`).catch(e => {
      if (e.status === 404) return null;
      throw e;
    });
  }

  setAccountData(userId, type, content) {
    return this.put(`user/${enc(userId)}/account_data/${enc(type)}`, content);
  }

  /** Uploads bytes, returns the mxc:// URI. */
  async upload(blob, filename, contentType) {
    const res = await fetch(`/_matrix/media/v3/upload?filename=${enc(filename || 'file')}`, {
      method: 'POST',
      headers: { Authorization: `Bearer ${this.token}`, 'Content-Type': contentType || 'application/octet-stream' },
      body: blob,
      credentials: 'same-origin',
    });
    const data = await res.json().catch(() => ({}));
    if (!res.ok) throw new MatrixError(res.status, data);
    return data.content_uri;
  }

  /**
   * Fetches media through the authenticated media endpoints and returns a
   * blob: URL (cached for the page's life). Thumbnails when w/h are given.
   */
  media(mxc, w, h) {
    const m = /^mxc:\/\/([^/]+)\/([^/?#]+)$/.exec(String(mxc || ''));
    if (!m) return Promise.resolve(null);
    const key = `${mxc}|${w || ''}|${h || ''}`;
    if (!this.mediaCache.has(key)) {
      const p = this.mediaBlob(mxc, w, h).then(b => (b ? URL.createObjectURL(b) : null)).catch(() => null);
      this.mediaCache.set(key, p);
    }
    return this.mediaCache.get(key);
  }

  async mediaBlob(mxc, w, h) {
    const m = /^mxc:\/\/([^/]+)\/([^/?#]+)$/.exec(String(mxc || ''));
    if (!m) return null;
    const [, server, id] = m;
    const paths = w
      ? [`/_matrix/client/v1/media/thumbnail/${enc(server)}/${enc(id)}?width=${w}&height=${h || w}&method=scale`,
        `/_matrix/client/v1/media/download/${enc(server)}/${enc(id)}`]
      : [`/_matrix/client/v1/media/download/${enc(server)}/${enc(id)}`];
    for (const p of paths) {
      const res = await fetch(p, { headers: { Authorization: `Bearer ${this.token}` }, credentials: 'same-origin' });
      if (res.ok) { const b = await res.blob(); return new Blob([b], { type: safeMime(b.type) }); }
    }
    return null;
  }
}
