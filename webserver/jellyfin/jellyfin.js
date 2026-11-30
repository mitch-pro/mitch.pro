/* /jellyfin/: a Jellyfin client whose every request goes through this site's
 * server (docs/jellyfin.md). The browser never contacts Jellyfin: art, the
 * HLS stream and subtitles all come from /api/jellyfin/*. */
(function () {
  'use strict';

  var TICKS = 10000000; // Jellyfin ticks per second
  var $ = function (id) { return document.getElementById(id); };
  var state = { status: null, views: [], route: '' };

  // ------------------------------------------------------------ helpers
  function api(path, opts) {
    opts = opts || {};
    var init = { credentials: 'same-origin', method: opts.method || 'GET', headers: {} };
    if (opts.body !== undefined) {
      init.method = 'POST';
      init.headers['Content-Type'] = 'application/json';
      init.headers['X-Mitch-Requested-With'] = '1';
      init.body = JSON.stringify(opts.body);
      if (opts.keepalive) init.keepalive = true;
    }
    return fetch(path, init).then(function (r) {
      if (r.status === 204) return {};
      return r.json().catch(function () { return {}; }).then(function (data) {
        if (!r.ok) {
          var err = new Error(data.error || 'Something went wrong.');
          err.status = r.status; err.code = data.code;
          if (data.code === 'not_linked' && !opts.quiet) showSignIn(data.error);
          if (data.code === 'passphrase_needed' && !opts.quiet) showUnlock('');
          throw err;
        }
        return data;
      });
    });
  }

  /* Builds an element. Text always goes in as textContent, never HTML:
   * titles and overviews come from Jellyfin metadata. */
  function h(tag, attrs, kids) {
    var el = document.createElement(tag);
    if (attrs) Object.keys(attrs).forEach(function (k) {
      var v = attrs[k];
      if (v === null || v === undefined || v === false) return;
      if (k === 'class') el.className = v;
      else if (k === 'text') el.textContent = v;
      else if (k.slice(0, 2) === 'on') el.addEventListener(k.slice(2), v);
      else el.setAttribute(k, v === true ? '' : v);
    });
    (kids || []).forEach(function (c) { if (c) el.appendChild(typeof c === 'string' ? document.createTextNode(c) : c); });
    return el;
  }

  function img(id, kind, w) { return '/api/jellyfin/image/' + id + '/' + kind + '?w=' + w; }

  function duration(ticks) {
    var s = Math.round((ticks || 0) / TICKS);
    var hrs = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60);
    return hrs ? hrs + 'h ' + m + 'm' : m + 'm';
  }

  function clock(ticks) {
    var s = Math.floor((ticks || 0) / TICKS);
    var hrs = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60), sec = s % 60;
    var mm = (hrs ? String(m).padStart(2, '0') : String(m));
    return (hrs ? hrs + ':' : '') + mm + ':' + String(sec).padStart(2, '0');
  }

  function epLabel(it) {
    var s = it.ParentIndexNumber, e = it.IndexNumber;
    if (s == null || e == null) return '';
    return 'S' + s + ':E' + e;
  }

  function setStatus(text) { $('jf-status').textContent = text || ''; }

  // ------------------------------------------------------------ sign in
  function b64(buf) {
    var bytes = new Uint8Array(buf), s = '';
    for (var i = 0; i < bytes.length; i++) s += String.fromCharCode(bytes[i]);
    return btoa(s);
  }
  function unb64(str) {
    var s = atob(str), out = new Uint8Array(s.length);
    for (var i = 0; i < s.length; i++) out[i] = s.charCodeAt(i);
    return out;
  }
  var utf8 = function (s) { return new TextEncoder().encode(s); };

  /* Encrypts a payload (a sign-in, or a passphrase) to the server's key:
   * ECDH P-256 with a one-off key of our own, HKDF-SHA256, AES-256-GCM. Must
   * match mitch_lib::jellyfin::TransportKey::open_payload. */
  function seal(payload) {
    var subtle = window.crypto && window.crypto.subtle;
    if (!subtle) return Promise.reject(new Error('This browser can\'t encrypt the sign-in. Use a current browser over HTTPS.'));
    return api('/api/jellyfin/key', { quiet: true }).then(function (k) {
      var skew = (k.now || Date.now()) - Date.now();
      return Promise.all([
        subtle.importKey('raw', unb64(k.publicKey), { name: 'ECDH', namedCurve: 'P-256' }, false, []),
        subtle.generateKey({ name: 'ECDH', namedCurve: 'P-256' }, false, ['deriveBits'])
      ]).then(function (keys) {
        var server = keys[0], mine = keys[1];
        return subtle.deriveBits({ name: 'ECDH', public: server }, mine.privateKey, 256).then(function (bits) {
          return subtle.importKey('raw', bits, 'HKDF', false, ['deriveKey']);
        }).then(function (ikm) {
          return subtle.deriveKey(
            { name: 'HKDF', hash: 'SHA-256', salt: utf8('mitch.pro jellyfin credentials v1'), info: utf8(k.kid) },
            ikm, { name: 'AES-GCM', length: 256 }, false, ['encrypt']);
        }).then(function (aes) {
          var iv = crypto.getRandomValues(new Uint8Array(12));
          var plain = utf8(JSON.stringify(Object.assign({}, payload, { ts: Date.now() + skew })));
          return Promise.all([
            subtle.encrypt({ name: 'AES-GCM', iv: iv, additionalData: utf8('jellyfin-link-v1') }, aes, plain),
            subtle.exportKey('raw', mine.publicKey)
          ]).then(function (r) {
            return { kid: k.kid, epk: b64(r[1]), iv: b64(iv), ct: b64(r[0]) };
          });
        });
      });
    });
  }

  // Seals `payload` and posts it; another server instance answering (a deploy
  // in progress) means a new key, so that's retried once.
  function sealedPost(path, payload, retried) {
    return seal(payload).then(function (body) {
      return api(path, { body: body, quiet: true });
    }).catch(function (e) {
      if (e.code === 'key_changed' && !retried) return sealedPost(path, payload, true);
      throw e;
    });
  }

  function hideAll() {
    stopPlayback();
    if ($('jf-detail').open) $('jf-detail').close();
    ['jf-app', 'jf-signin', 'jf-unlock'].forEach(function (id) { $(id).hidden = true; });
    $('jf-signout').hidden = true;
    $('jf-saved').hidden = true;
    setStatus('');
  }

  /* The sign-in form. `change`: the user is already signed in and only wants
   * to change how the sign-in is saved, so there's a Cancel. */
  function showSignIn(message, change) {
    hideAll();
    $('jf-signin').hidden = false;
    $('jf-signin-title').textContent = change ? 'Change how your sign-in is saved' : 'Sign in';
    $('jf-signin-btn').textContent = change ? 'Save' : 'Sign in';
    $('jf-signin-cancel').hidden = !change;
    if (change && state.status && state.status.username) $('jf-user').value = state.status.username;
    $('jf-sub').textContent = state.status && state.status.server ? 'Sign in with your account on ' + state.status.server + '.' : '';
    var errEl = $('jf-signin-error');
    errEl.hidden = !message; errEl.textContent = message || '';
  }

  function showUnlock(message) {
    hideAll();
    var who = state.status && state.status.username;
    $('jf-unlock').hidden = false;
    $('jf-unlock-user').value = who || '';
    $('jf-unlock-desc').textContent = 'Your session expired. Your sign-in' + (who ? ' for ' + who : '') + ' is saved, locked with your passphrase.';
    var errEl = $('jf-unlock-error');
    errEl.hidden = !message; errEl.textContent = message || '';
    $('jf-unlock-pp').focus();
  }

  var SAVED_TEXT = {
    server: ['Your sign-in is saved on this server, encrypted with the site\'s key.', 'Change'],
    passphrase: ['Your sign-in is saved on this server, locked with your passphrase.', 'Change'],
    none: ['Your sign-in isn\'t saved. You\'ll sign in again when a session expires.', 'Save it']
  };

  function showApp() {
    hideAll();
    var st = state.status;
    $('jf-app').hidden = false;
    $('jf-signout').hidden = false;
    $('jf-sub').textContent = 'Signed in as ' + st.username + ' on ' + st.server + '.';
    var saved = SAVED_TEXT[st.saved] || SAVED_TEXT.none;
    $('jf-saved').hidden = false;
    $('jf-saved-text').textContent = saved[0];
    $('jf-saved-change').textContent = saved[1];
    $('jf-saved-forget').hidden = st.saved === 'none';
    $('jf-tab-requests').hidden = !st.seerr;
    route();
  }

  function storeChoice() {
    var c = document.querySelector('input[name="store"]:checked');
    return c ? c.value : 'server';
  }
  document.querySelectorAll('input[name="store"]').forEach(function (r) {
    r.addEventListener('change', function () { $('jf-passphrase-fields').hidden = storeChoice() !== 'passphrase'; });
  });

  $('jf-signin-form').addEventListener('submit', function (ev) {
    ev.preventDefault();
    var btn = $('jf-signin-btn'), label = btn.textContent;
    var user = $('jf-user').value.trim(), pass = $('jf-pass').value, store = storeChoice();
    var payload = { username: user, password: pass, store: store };
    var errEl = $('jf-signin-error');
    if (!user) return;
    if (store === 'passphrase') {
      var pp = $('jf-pp').value;
      var problem = pp.length < 8 ? 'Use a passphrase of at least 8 characters.' : pp !== $('jf-pp2').value ? 'The passphrases don\'t match.' : '';
      if (problem) { errEl.hidden = false; errEl.textContent = problem; return; }
      payload.passphrase = pp;
    }
    btn.disabled = true; btn.textContent = 'Signing in…';
    errEl.hidden = true;
    sealedPost('/api/jellyfin/link', payload).then(function (st) {
      ['jf-pass', 'jf-pp', 'jf-pp2'].forEach(function (id) { $(id).value = ''; });
      state.status = st;
      showApp();
    }).catch(function (e) {
      errEl.hidden = false; errEl.textContent = e.message;
    }).then(function () {
      btn.disabled = false; btn.textContent = label;
    });
  });
  $('jf-signin-cancel').addEventListener('click', function () { showApp(); });

  $('jf-unlock-form').addEventListener('submit', function (ev) {
    ev.preventDefault();
    var btn = $('jf-unlock-btn'), errEl = $('jf-unlock-error');
    btn.disabled = true; errEl.hidden = true;
    sealedPost('/api/jellyfin/unlock', { passphrase: $('jf-unlock-pp').value }).then(function (st) {
      $('jf-unlock-pp').value = '';
      state.status = st;
      if (st.linked) showApp(); else showSignIn('');
    }).catch(function (e) {
      if (e.code === 'not_linked' || e.code === 'not_saved') { showSignIn(e.message); return; }
      errEl.hidden = false; errEl.textContent = e.message;
    }).then(function () { btn.disabled = false; });
  });
  $('jf-unlock-password').addEventListener('click', function () { showSignIn(''); });

  $('jf-saved-change').addEventListener('click', function () { showSignIn('', true); });
  $('jf-saved-forget').addEventListener('click', function () {
    var btn = $('jf-saved-forget');
    btn.disabled = true;
    api('/api/jellyfin/forget', { body: {} }).then(function () {
      state.status.saved = 'none';
      showApp();
    }).catch(function (e) { setStatus(e.message); }).then(function () { btn.disabled = false; });
  });

  $('jf-signout').addEventListener('click', function () {
    var btn = $('jf-signout');
    btn.disabled = true;
    view().replaceChildren();
    api('/api/jellyfin/unlink', { body: {}, quiet: true }).catch(function () {}).then(function () {
      btn.disabled = false;
      state.status.linked = false;
      state.status.saved = 'none';
      showSignIn('');
    });
  });

  // ------------------------------------------------------------- cards
  function wideFor(it) { return it.Type === 'Episode' || it.Type === 'Video' || it.CollectionType; }

  function card(it, opts) {
    opts = opts || {};
    var wide = opts.wide;
    var art = h('span', { class: 'jf-art' + (wide ? ' wide' : '') });
    var imgId = wide ? (it.BackdropId || it.PrimaryId) : it.PrimaryId;
    var kind = wide && it.BackdropId ? 'Backdrop' : 'Primary';
    if (wide && it.Type === 'Episode' && it.PrimaryId === it.Id) { imgId = it.Id; kind = 'Primary'; }
    if (imgId) {
      art.appendChild(h('img', { src: img(imgId, kind, wide ? 520 : 300), alt: '', loading: 'lazy',
        onerror: function () { this.remove(); } }));
    }
    art.insertBefore(h('span', { class: 'jf-noart', text: it.Name || '' }), art.firstChild);
    var ud = it.UserData || {};
    if (ud.PlayedPercentage > 0 && ud.PlayedPercentage < 100 && !ud.Played) {
      var bar = h('span', { class: 'jf-progress' }, [h('span')]);
      bar.firstChild.style.width = Math.max(2, Math.min(100, ud.PlayedPercentage)) + '%';
      art.appendChild(bar);
    }
    if (ud.Played) art.appendChild(h('span', { class: 'jf-badge', title: 'Watched', text: '✓' }));
    else if (ud.UnplayedItemCount > 0) art.appendChild(h('span', { class: 'jf-badge', title: ud.UnplayedItemCount + ' unwatched', text: String(ud.UnplayedItemCount) }));
    var title = it.Type === 'Episode' ? (it.SeriesName || it.Name) : it.Name;
    var sub = '';
    if (it.Type === 'Episode') sub = [epLabel(it), it.Name].filter(Boolean).join(' · ');
    else if (it.ProductionYear) sub = String(it.ProductionYear);
    return h('button', { type: 'button', class: 'jf-card', onclick: function () { openItem(it); } },
      [art, h('span', { class: 'jf-card-title', text: title || '' }), sub ? h('span', { class: 'jf-card-sub', text: sub }) : null]);
  }

  function shelf(title, items, wide) {
    if (!items || !items.length) return null;
    return h('section', { class: 'jf-shelf' }, [
      h('h2', { text: title }),
      h('div', { class: 'jf-row' + (wide ? ' wide' : '') }, items.map(function (it) { return card(it, { wide: wide }); }))
    ]);
  }

  /* Opening an item: folders and libraries browse, seasons open their
   * series, everything else shows its details. */
  function openItem(it) {
    if (it.CollectionType || (it.IsFolder && ['Series', 'Season', 'BoxSet'].indexOf(it.Type) < 0)) {
      location.hash = '#library/' + it.Id + '/' + encodeURIComponent(it.Name || '');
      return;
    }
    if (it.Type === 'Season') { showDetail(it.SeriesId, it.Id); return; }
    showDetail(it.Id);
  }

  // ------------------------------------------------------------- views
  function view() { return $('jf-view'); }
  function loading() { view().replaceChildren(h('p', { class: 'jf-empty', text: 'Loading…' })); }
  function failed(e) {
    if (e.code === 'not_linked' || e.code === 'passphrase_needed') return;
    view().replaceChildren(h('p', { class: 'jf-error', text: e.message }));
  }

  function renderHome() {
    loading();
    api('/api/jellyfin/home').then(function (d) {
      state.views = d.views || [];
      var parts = [
        shelf('Continue watching', d.resume, true),
        shelf('Next up', d.nextUp, true),
        shelf('Recently added', d.latest, false),
        shelf('Libraries', d.views, true)
      ].filter(Boolean);
      if (!parts.length) parts = [h('p', { class: 'jf-empty', text: 'Nothing here yet.' })];
      view().replaceChildren.apply(view(), parts);
    }).catch(failed);
  }

  function renderLibraries() {
    loading();
    api('/api/jellyfin/home').then(function (d) {
      state.views = d.views || [];
      if (!state.views.length) { view().replaceChildren(h('p', { class: 'jf-empty', text: 'No libraries.' })); return; }
      view().replaceChildren(h('div', { class: 'jf-grid wide' }, state.views.map(function (v) { return card(v, { wide: true }); })));
    }).catch(failed);
  }

  /* A paged grid. `base` is the API path with its query, minus `start`. */
  function pagedGrid(head, base, wideAll) {
    var grid = h('div', { class: 'jf-grid' + (wideAll ? ' wide' : '') });
    var more = h('button', { type: 'button', class: 'btn-ghost jf-more', text: 'Load more', hidden: true });
    var start = 0;
    function page() {
      more.disabled = true;
      return api(base + '&start=' + start).then(function (d) {
        (d.items || []).forEach(function (it) { grid.appendChild(card(it, { wide: wideAll })); });
        start += (d.items || []).length;
        more.hidden = start >= (d.total || 0) || !(d.items || []).length;
        more.disabled = false;
        if (!start) grid.replaceWith(h('p', { class: 'jf-empty', text: 'Nothing here.' }));
      });
    }
    more.addEventListener('click', function () { page().catch(failed); });
    loading();
    page().then(function () {
      view().replaceChildren.apply(view(), [head, grid, more].filter(Boolean));
    }).catch(failed);
  }

  function renderLibrary(id, name, sort) {
    var select = h('select', { class: 'jf-sort', 'aria-label': 'Sort by', onchange: function () {
      location.hash = '#library/' + id + '/' + encodeURIComponent(name) + '/' + this.value;
    } }, [['name', 'Name'], ['added', 'Date added'], ['year', 'Year'], ['rating', 'Rating']].map(function (o) {
      return h('option', { value: o[0], text: o[1], selected: o[0] === (sort || 'name') });
    }));
    var head = h('div', { class: 'jf-crumbs' }, [h('h2', { text: name || 'Library' }), select]);
    pagedGrid(head, '/api/jellyfin/items?parent=' + id + '&sort=' + encodeURIComponent(sort || 'name'), false);
  }

  function renderHistory() {
    pagedGrid(h('div', { class: 'jf-crumbs' }, [h('h2', { text: 'Watched' })]), '/api/jellyfin/history?x=1', true);
  }

  function renderSearch(q) {
    $('jf-q').value = q;
    pagedGrid(h('div', { class: 'jf-crumbs' }, [h('h2', { text: 'Results for “' + q + '”' })]),
      '/api/jellyfin/items?q=' + encodeURIComponent(q), false);
  }

  $('jf-search').addEventListener('submit', function (ev) {
    ev.preventDefault();
    var q = $('jf-q').value.trim();
    if (q) location.hash = '#search/' + encodeURIComponent(q);
  });

  function route() {
    if (!state.status || !state.status.linked) return;
    var parts = (location.hash.replace(/^#/, '') || 'home').split('/');
    var tab = parts[0];
    document.querySelectorAll('.jf-tabs .tab-btn').forEach(function (a) {
      var on = a.dataset.tab === tab || (tab === 'library' && a.dataset.tab === 'libraries');
      if (on && a.hidden) on = false;
      if (on) a.setAttribute('aria-current', 'page'); else a.removeAttribute('aria-current');
    });
    setStatus('');
    // Requests has its own search box (Seerr); the library search would be a second one.
    $('jf-search').hidden = tab === 'requests';
    if (tab === 'libraries') renderLibraries();
    else if (tab === 'library' && parts[1]) renderLibrary(parts[1], decodeURIComponent(parts[2] || ''), parts[3]);
    else if (tab === 'history') renderHistory();
    else if (tab === 'search' && parts[1]) renderSearch(decodeURIComponent(parts[1]));
    else if (tab === 'requests' && state.status.seerr) renderRequests(decodeURIComponent(parts[1] || ''));
    else renderHome();
  }
  window.addEventListener('hashchange', route);

  // ------------------------------------------------------------ detail
  var detail = $('jf-detail');
  $('jf-detail-close').addEventListener('click', function () { detail.close(); });
  detail.addEventListener('click', function (ev) { if (ev.target === detail) detail.close(); });

  function markButton(it, onChange) {
    var played = !!(it.UserData && it.UserData.Played);
    var btn = h('button', { type: 'button', class: 'btn-ghost' });
    function label() { btn.textContent = played ? 'Mark unwatched' : 'Mark watched'; }
    label();
    btn.addEventListener('click', function () {
      btn.disabled = true;
      api('/api/jellyfin/played', { body: { id: it.Id, played: !played } }).then(function (r) {
        played = r.played; it.UserData = it.UserData || {}; it.UserData.Played = played;
        if (played) it.UserData.PlaybackPositionTicks = 0;
        label();
        if (onChange) onChange();
      }).catch(function (e) { setStatus(e.message); }).then(function () { btn.disabled = false; });
    });
    return btn;
  }

  function playButtons(it) {
    var pos = (it.UserData && it.UserData.PlaybackPositionTicks) || 0;
    var out = [];
    if (pos > 0) {
      out.push(h('button', { type: 'button', class: 'btn-primary', text: 'Resume from ' + clock(pos), onclick: function () { play(it, pos); } }));
      out.push(h('button', { type: 'button', class: 'btn-ghost', text: 'Play from start', onclick: function () { play(it, 0); } }));
    } else {
      out.push(h('button', { type: 'button', class: 'btn-primary', text: 'Play', onclick: function () { play(it, 0); } }));
    }
    return out;
  }

  function metaLine(it) {
    var bits = [];
    if (it.Type === 'Episode') bits.push([it.SeriesName, epLabel(it)].filter(Boolean).join(' · '));
    if (it.ProductionYear) bits.push(String(it.ProductionYear));
    if (it.RunTimeTicks && it.Type !== 'Series') bits.push(duration(it.RunTimeTicks));
    if (it.OfficialRating) bits.push(it.OfficialRating);
    if (it.CommunityRating) bits.push('★ ' + Number(it.CommunityRating).toFixed(1));
    if (it.Genres && it.Genres.length) bits.push(it.Genres.slice(0, 3).join(', '));
    return bits.join(' · ');
  }

  function showDetail(id, seasonId) {
    state.detail = { id: id, seasonId: seasonId };
    var body = $('jf-detail-body'), hero = $('jf-detail-hero');
    body.replaceChildren(h('p', { class: 'jf-empty', text: 'Loading…' }));
    hero.className = 'jf-detail-hero none'; hero.style.backgroundImage = '';
    if (!detail.open) detail.showModal();
    api('/api/jellyfin/item?id=' + id).then(function (d) {
      var it = d.item;
      if (it.BackdropId) {
        hero.className = 'jf-detail-hero';
        hero.style.backgroundImage = 'url("' + img(it.BackdropId, 'Backdrop', 1280) + '")';
      }
      var poster = h('span', { class: 'jf-art' + (it.Type === 'Episode' ? ' wide' : '') });
      if (it.PrimaryId) poster.appendChild(h('img', { src: img(it.PrimaryId, 'Primary', 300), alt: '' }));
      var info = h('div', null, [
        h('h2', { id: 'jf-detail-title', text: it.Name || '' }),
        h('p', { class: 'jf-meta', text: metaLine(it) })
      ]);
      if (it.Type !== 'Series') {
        info.appendChild(h('div', { class: 'jf-actions' }, playButtons(it).concat([markButton(it, function () { showDetail(id); })])));
      } else {
        info.appendChild(h('div', { class: 'jf-actions' }, [markButton(it, function () { showDetail(id, seasonId); })]));
      }
      var parts = [h('div', { class: 'jf-detail-top' }, [poster, info])];
      if (it.Overview) parts.push(h('p', { class: 'jf-overview', text: it.Overview }));
      if (d.seasons && d.seasons.length) {
        var eps = h('ol', { class: 'jf-episodes' });
        var tabs = h('div', { class: 'jf-seasons', role: 'tablist' });
        var pick = function (s) {
          tabs.querySelectorAll('.tab-btn').forEach(function (b) { b.classList.toggle('active', b.dataset.id === s.Id); b.setAttribute('aria-selected', b.dataset.id === s.Id); });
          loadEpisodes(it.Id, s.Id, eps);
        };
        d.seasons.forEach(function (s) {
          tabs.appendChild(h('button', { type: 'button', role: 'tab', class: 'tab-btn', 'data-id': s.Id, text: s.Name || ('Season ' + s.IndexNumber), onclick: function () { pick(s); } }));
        });
        parts.push(tabs, eps);
        var first = d.seasons.filter(function (s) { return s.Id === seasonId; })[0] ||
          d.seasons.filter(function (s) { return !(s.UserData && s.UserData.Played); })[0] || d.seasons[0];
        pick(first);
      }
      body.replaceChildren.apply(body, parts);
    }).catch(function (e) {
      if (e.code !== 'not_linked') body.replaceChildren(h('p', { class: 'jf-error', text: e.message }));
    });
  }

  function loadEpisodes(seriesId, seasonId, list) {
    list.replaceChildren(h('li', { class: 'jf-empty', text: 'Loading…' }));
    api('/api/jellyfin/episodes?series=' + seriesId + '&season=' + seasonId).then(function (d) {
      var items = d.items || [];
      if (!items.length) { list.replaceChildren(h('li', { class: 'jf-empty', text: 'No episodes.' })); return; }
      list.replaceChildren.apply(list, items.map(function (ep) {
        var art = h('span', { class: 'jf-art', role: 'button', tabindex: '0', 'aria-label': 'Play ' + (ep.Name || ''), onclick: function () { play(ep, (ep.UserData && ep.UserData.PlaybackPositionTicks) || 0); } });
        if (ep.PrimaryId === ep.Id) art.appendChild(h('img', { src: img(ep.Id, 'Primary', 400), alt: '', loading: 'lazy' }));
        var ud = ep.UserData || {};
        if (ud.PlayedPercentage > 0 && !ud.Played) {
          var bar = h('span', { class: 'jf-progress' }, [h('span')]);
          bar.firstChild.style.width = Math.min(100, ud.PlayedPercentage) + '%';
          art.appendChild(bar);
        }
        if (ud.Played) art.appendChild(h('span', { class: 'jf-badge', title: 'Watched', text: '✓' }));
        var meta = [ep.IndexNumber != null ? 'Episode ' + ep.IndexNumber : '', ep.RunTimeTicks ? duration(ep.RunTimeTicks) : ''].filter(Boolean).join(' · ');
        return h('li', { class: 'jf-ep' }, [
          art,
          h('div', null, [h('h3', { text: (ep.IndexNumber != null ? ep.IndexNumber + '. ' : '') + (ep.Name || '') }),
            h('p', { class: 'jf-ep-meta', text: meta }), ep.Overview ? h('p', { text: ep.Overview }) : null]),
          h('div', { class: 'jf-ep-actions' }, playButtons(ep).slice(0, 1).concat([markButton(ep, function () { loadEpisodes(seriesId, seasonId, list); })]))
        ]);
      }));
    }).catch(function (e) {
      if (e.code !== 'not_linked') list.replaceChildren(h('li', { class: 'jf-error', text: e.message }));
    });
  }

  // ---------------------------------------------------------- requests
  // Seerr, through /api/jellyfin/seerr/* (docs/jellyfin.md, "Seerr").
  function tmdbImg(file, size) { return '/api/jellyfin/seerr/image/' + size + '/' + file; }

  // Media status: 1 unknown, 2 pending, 3 processing, 4 partly, 5 available.
  function mediaLabel(status) {
    return { 2: 'Requested', 3: 'Processing', 4: 'Partly available', 5: 'Available' }[status] || '';
  }
  // A request's state, worded from the media's state once it's further along.
  function requestLabel(r) {
    if (r.mediaStatus === 5) return 'Available';
    if (r.mediaStatus === 4) return 'Partly available';
    return { 1: 'Waiting for approval', 2: r.mediaStatus === 3 ? 'Processing' : 'Approved', 3: 'Declined', 4: 'Failed', 5: 'Available' }[r.status] || '';
  }

  function requestCard(m) {
    var art = h('span', { class: 'jf-art' });
    art.appendChild(h('span', { class: 'jf-noart', text: m.title || '' }));
    if (m.poster) art.appendChild(h('img', { src: tmdbImg(m.poster, 'w300'), alt: '', loading: 'lazy', onerror: function () { this.remove(); } }));
    var label = mediaLabel(m.status);
    if (label) art.appendChild(h('span', { class: 'jf-pill' + (m.status === 5 ? ' ok' : ''), text: label }));
    var sub = [m.year, m.type === 'tv' ? 'Series' : 'Movie'].filter(Boolean).join(' · ');
    return h('button', { type: 'button', class: 'jf-card', onclick: function () { showRequestDetail(m.type, m.id); } },
      [art, h('span', { class: 'jf-card-title', text: m.title || '' }), h('span', { class: 'jf-card-sub', text: sub })]);
  }

  /* A grid of Seerr results with "Load more". `url` takes the page number. */
  function seerrGrid(url) {
    var grid = h('div', { class: 'jf-grid' });
    var more = h('button', { type: 'button', class: 'btn-ghost jf-more', text: 'Load more', hidden: true });
    var wrap = h('div', null, [grid, more]);
    var page = 0;
    function next() {
      more.disabled = true;
      return api(url(page + 1)).then(function (d) {
        page = d.page || page + 1;
        (d.results || []).forEach(function (m) { grid.appendChild(requestCard(m)); });
        more.hidden = page >= (d.totalPages || 1) || !(d.results || []).length;
        more.disabled = false;
        if (!grid.children.length) wrap.replaceChildren(h('p', { class: 'jf-empty', text: 'Nothing found.' }));
      });
    }
    more.addEventListener('click', function () { next().catch(failed); });
    return { el: wrap, load: next };
  }

  function myRequests() {
    var list = h('ul', { class: 'jf-requests' });
    var more = h('button', { type: 'button', class: 'btn-ghost jf-more', text: 'Load more', hidden: true });
    var wrap = h('section', { class: 'jf-shelf' }, [h('h2', { text: 'My requests' }), list, more]);
    var page = 0, shown = 0;
    function row(r) {
      var art = h('span', { class: 'jf-art jf-req-art' });
      if (r.poster) art.appendChild(h('img', { src: tmdbImg(r.poster, 'w185'), alt: '', loading: 'lazy' }));
      var what = r.type === 'tv' ? (r.seasons.length ? 'Season' + (r.seasons.length > 1 ? 's ' : ' ') + r.seasons.join(', ') : 'Series') : 'Movie';
      var when = r.createdAt ? new Date(r.createdAt).toLocaleDateString() : '';
      var actions = [];
      if (r.status === 1) {
        actions.push(h('button', { type: 'button', class: 'btn-ghost', text: 'Cancel', onclick: function () {
          var b = this; b.disabled = true;
          api('/api/jellyfin/seerr/cancel', { body: { id: r.id } }).then(function () {
            li.remove();
            if (!list.children.length) list.appendChild(h('li', { class: 'jf-empty', text: 'You haven\'t requested anything yet.' }));
          })
            .catch(function (e) { b.disabled = false; setStatus(e.message); });
        } }));
      }
      var li = h('li', { class: 'jf-req' }, [
        art,
        h('button', { type: 'button', class: 'jf-req-main', onclick: function () { showRequestDetail(r.type, r.tmdbId); } }, [
          h('strong', { text: (r.title || 'Untitled') + (r.year ? ' (' + r.year + ')' : '') }),
          h('span', { class: 'jf-card-sub', text: [what, when].filter(Boolean).join(' · ') })
        ]),
        h('span', { class: 'jf-pill static' + (r.mediaStatus === 5 ? ' ok' : r.status === 3 || r.status === 4 ? ' bad' : ''), text: requestLabel(r) }),
        h('div', { class: 'jf-req-actions' }, actions)
      ]);
      return li;
    }
    function next() {
      more.disabled = true;
      return api('/api/jellyfin/seerr/requests?page=' + (page + 1)).then(function (d) {
        page += 1;
        (d.requests || []).forEach(function (r) { list.appendChild(row(r)); });
        shown += (d.requests || []).length;
        more.hidden = shown >= (d.total || 0) || !(d.requests || []).length;
        more.disabled = false;
        if (!shown) list.replaceChildren(h('li', { class: 'jf-empty', text: 'You haven\'t requested anything yet.' }));
      });
    }
    more.addEventListener('click', function () { next().catch(failed); });
    return { el: wrap, load: next };
  }

  function renderRequests(q) {
    var input = h('input', { type: 'search', maxlength: '100', placeholder: 'Search for a movie or show to request', 'aria-label': 'Search for a movie or show to request', value: q });
    var form = h('form', { class: 'jf-req-search', role: 'search', onsubmit: function (ev) {
      ev.preventDefault();
      var v = input.value.trim();
      location.hash = v ? '#requests/' + encodeURIComponent(v) : '#requests';
    } }, [input, h('button', { type: 'submit', class: 'btn-primary', text: 'Search' })]);
    loading();
    if (q) {
      var results = seerrGrid(function (p) { return '/api/jellyfin/seerr/search?q=' + encodeURIComponent(q) + '&page=' + p; });
      results.load().then(function () {
        view().replaceChildren(form, h('div', { class: 'jf-crumbs' }, [h('h2', { text: 'Results for “' + q + '”' })]), results.el);
      }).catch(failed);
      return;
    }
    var mine = myRequests();
    var trending = seerrGrid(function (p) { return '/api/jellyfin/seerr/discover?page=' + p; });
    Promise.all([mine.load(), trending.load()]).then(function () {
      view().replaceChildren(form, mine.el, h('section', { class: 'jf-shelf' }, [h('h2', { text: 'Trending' }), trending.el]));
    }).catch(failed);
  }

  function showRequestDetail(type, id) {
    var body = $('jf-detail-body'), hero = $('jf-detail-hero');
    state.detail = null;
    body.replaceChildren(h('p', { class: 'jf-empty', text: 'Loading…' }));
    hero.className = 'jf-detail-hero none'; hero.style.backgroundImage = '';
    if (!detail.open) detail.showModal();
    api('/api/jellyfin/seerr/media?type=' + type + '&id=' + id).then(function (m) {
      if (m.backdrop) {
        hero.className = 'jf-detail-hero';
        hero.style.backgroundImage = 'url("' + tmdbImg(m.backdrop, 'w1280') + '")';
      }
      var poster = h('span', { class: 'jf-art' });
      if (m.poster) poster.appendChild(h('img', { src: tmdbImg(m.poster, 'w300'), alt: '' }));
      var meta = [m.year, type === 'tv' ? 'Series' : 'Movie', m.runtime ? m.runtime + ' min' : '', (m.genres || []).slice(0, 3).join(', ')].filter(Boolean).join(' · ');
      var status = h('p', { class: 'jf-error', role: 'status', hidden: true });
      var actions = h('div', { class: 'jf-actions' });
      if (m.jellyfinId && (m.status === 4 || m.status === 5)) {
        actions.appendChild(h('button', { type: 'button', class: 'btn-primary', text: 'Open in library', onclick: function () { showDetail(m.jellyfinId); } }));
      }
      var seasonList = null;
      function send(payload, btn) {
        btn.disabled = true; status.hidden = true;
        api('/api/jellyfin/seerr/request', { body: payload }).then(function () {
          showRequestDetail(type, id);
        }).catch(function (e) {
          btn.disabled = false; status.hidden = false; status.textContent = e.message;
        });
      }
      if (type === 'movie') {
        var done = m.status >= 2 && m.status !== 6;
        var b = h('button', { type: 'button', class: done ? 'btn-ghost' : 'btn-primary', text: done ? mediaLabel(m.status) || 'Requested' : 'Request', disabled: done });
        if (!done) b.addEventListener('click', function () { send({ type: 'movie', id: m.id }, b); });
        actions.appendChild(b);
      } else {
        var open = (m.seasons || []).filter(function (s) { return !(s.status >= 2 && s.status !== 6) && !s.requested; });
        seasonList = h('ul', { class: 'jf-season-pick' }, (m.seasons || []).map(function (s) {
          var taken = (s.status >= 2 && s.status !== 6) || s.requested;
          var box = h('input', { type: 'checkbox', value: String(s.number), disabled: taken });
          box.checked = taken;
          var note = taken ? (mediaLabel(s.status) || 'Requested') : '';
          return h('li', null, [h('label', null, [box, h('span', { text: (s.name || 'Season ' + s.number) + (s.episodes ? ' · ' + s.episodes + ' episodes' : '') }), note ? h('span', { class: 'jf-card-sub', text: ' ' + note }) : null])]);
        }));
        if (open.length) {
          var all = h('button', { type: 'button', class: 'btn-ghost', text: 'Select all', onclick: function () {
            seasonList.querySelectorAll('input:not(:disabled)').forEach(function (c) { c.checked = true; });
          } });
          var req = h('button', { type: 'button', class: 'btn-primary', text: 'Request selected seasons' });
          req.addEventListener('click', function () {
            var picked = Array.prototype.map.call(seasonList.querySelectorAll('input:not(:disabled):checked'), function (c) { return Number(c.value); });
            if (!picked.length) { status.hidden = false; status.textContent = 'Pick at least one season.'; return; }
            send({ type: 'tv', id: m.id, seasons: picked }, req);
          });
          actions.appendChild(req); actions.appendChild(all);
        } else if (!actions.children.length) {
          actions.appendChild(h('button', { type: 'button', class: 'btn-ghost', text: mediaLabel(m.status) || 'Requested', disabled: true }));
        }
      }
      var parts = [h('div', { class: 'jf-detail-top' }, [poster, h('div', null, [
        h('h2', { id: 'jf-detail-title', text: m.title || '' }),
        h('p', { class: 'jf-meta', text: meta }),
        actions
      ])]), status];
      if (m.overview) parts.push(h('p', { class: 'jf-overview', text: m.overview }));
      if (seasonList) parts.push(h('h3', { class: 'jf-subhead', text: 'Seasons' }), seasonList);
      body.replaceChildren.apply(body, parts);
    }).catch(function (e) {
      if (e.code !== 'not_linked' && e.code !== 'passphrase_needed') body.replaceChildren(h('p', { class: 'jf-error', text: e.message }));
    });
  }

  // ------------------------------------------------------------ player
  var video = $('jf-video');
  var player = $('jf-player');
  var session = null; // { item, mediaSourceId, playSessionId, hls, timer, started }

  function report(event, extra) {
    if (!session) return Promise.resolve();
    var body = {
      event: event, itemId: session.item.Id, mediaSourceId: session.mediaSourceId,
      playSessionId: session.playSessionId,
      positionTicks: Math.floor((video.currentTime || 0) * TICKS), isPaused: video.paused
    };
    return api('/api/jellyfin/progress', { body: body, keepalive: event === 'stop', quiet: true }).catch(function () {});
  }

  function playerMsg(text) { var m = $('jf-player-msg'); m.textContent = text || ''; m.hidden = !text; }

  function stopPlayback() {
    if (!session) return;
    var s = session;
    report('stop');
    clearInterval(s.timer);
    if (s.hls) s.hls.destroy();
    session = null;
    video.pause();
    video.removeAttribute('src');
    video.querySelectorAll('track').forEach(function (t) { t.remove(); });
    video.load();
  }

  function closePlayer() {
    stopPlayback();
    if (player.open) player.close();
    document.body.style.overflow = '';
    if (document.fullscreenElement) document.exitFullscreen().catch(function () {});
    // Back to where play was pressed, showing the new resume point.
    var back = state.returnTo;
    state.returnTo = null;
    if ($('jf-app').hidden) return; // the session ended; a sign-in form is showing
    if (back) showDetail(back.id, back.seasonId); else route();
  }
  $('jf-player-close').addEventListener('click', closePlayer);
  // Escape closes the dialog: stop playback and report the position first.
  player.addEventListener('cancel', function (ev) { ev.preventDefault(); closePlayer(); });

  function attach(url, startSec) {
    var Hls = window.Hls;
    if (Hls && Hls.isSupported()) {
      var hls = new Hls({ startPosition: startSec > 0 ? startSec : -1, maxBufferLength: 30 });
      session.hls = hls;
      hls.on(Hls.Events.ERROR, function (_e, data) {
        if (!data.fatal) return;
        if (data.type === Hls.ErrorTypes.NETWORK_ERROR) { hls.startLoad(); return; }
        if (data.type === Hls.ErrorTypes.MEDIA_ERROR) { hls.recoverMediaError(); return; }
        playerMsg('Playback failed. Try again.');
      });
      hls.loadSource(url);
      hls.attachMedia(video);
    } else if (video.canPlayType('application/vnd.apple.mpegurl')) {
      video.src = url;
      if (startSec > 0) video.addEventListener('loadedmetadata', function once() {
        video.removeEventListener('loadedmetadata', once);
        video.currentTime = startSec;
      });
    } else {
      playerMsg('This browser can\'t play the stream.');
      return;
    }
    video.play().catch(function () {});
  }

  function play(it, startTicks, audioIndex) {
    var resumeSec = (startTicks || 0) / TICKS;
    stopPlayback();
    // The detail dialog is modal (top layer): it has to close for the player.
    if (detail.open) { state.returnTo = state.detail; detail.close(); }
    if (!player.open) player.showModal();
    document.body.style.overflow = 'hidden';
    $('jf-player-title').textContent = it.Type === 'Episode' ? [it.SeriesName, epLabel(it), it.Name].filter(Boolean).join(' · ') : (it.Name || '');
    playerMsg('Starting…');
    var body = { id: it.Id };
    if (audioIndex != null) body.audio = audioIndex;
    api('/api/jellyfin/play', { body: body }).then(function (p) {
      session = { item: p.item || it, mediaSourceId: p.mediaSourceId, playSessionId: p.playSessionId, hls: null, timer: null, started: false };
      // Audio tracks: switching restarts the stream with the other track.
      var audio = $('jf-audio');
      audio.replaceChildren.apply(audio, (p.audio || []).map(function (a) {
        return h('option', { value: a.index, text: a.label, selected: a.selected });
      }));
      $('jf-audio-wrap').hidden = (p.audio || []).length < 2;
      audio.onchange = function () { play(session.item, Math.floor(video.currentTime * TICKS), Number(audio.value)); };
      // Subtitles: text tracks served as WebVTT.
      var subs = $('jf-subs');
      subs.replaceChildren(h('option', { value: '', text: 'Off' }));
      (p.subtitles || []).forEach(function (s, i) {
        subs.appendChild(h('option', { value: String(i), text: s.label }));
        video.appendChild(h('track', { kind: 'subtitles', src: s.url, srclang: s.lang || 'und', label: s.label }));
      });
      $('jf-subs-wrap').hidden = !(p.subtitles || []).length;
      subs.onchange = function () {
        for (var i = 0; i < video.textTracks.length; i++) video.textTracks[i].mode = String(i) === subs.value ? 'showing' : 'disabled';
      };
      setTimeout(subs.onchange, 0);
      attach(p.url, resumeSec);
      session.timer = setInterval(function () { if (session && session.started && !video.paused) report('progress'); }, 10000);
    }).catch(function (e) {
      if (e.code === 'not_linked' || e.code === 'passphrase_needed') { closePlayer(); return; }
      playerMsg(e.message);
    });
  }

  video.addEventListener('playing', function () {
    playerMsg('');
    if (session && !session.started) { session.started = true; report('start'); }
  });
  video.addEventListener('waiting', function () { if (session && session.started) playerMsg(''); });
  video.addEventListener('pause', function () { if (session && session.started && !video.ended) report('progress'); });
  video.addEventListener('seeked', function () { if (session && session.started) report('progress'); });
  video.addEventListener('ended', function () { closePlayer(); });
  window.addEventListener('pagehide', function () { stopPlayback(); });

  // ------------------------------------------------------------- start
  api('/api/jellyfin/status', { quiet: true }).then(function (st) {
    state.status = st;
    if (st.linked) showApp(); else if (st.needsPassphrase) showUnlock(''); else showSignIn('');
  }).catch(function (e) {
    setStatus(e.code === 'not_configured' ? 'Jellyfin isn\'t set up on this server.' : e.message);
  });
})();
