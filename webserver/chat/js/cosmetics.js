// Equipped shop cosmetics (name color, badge, chat effect, profile effect) for
// people in chat. Loadouts come from GET /api/matrix/cosmetics in batches and
// are cached for the page's life; /cosmetics.css styles the data-mx-*
// attributes set here.

const BADGES = {
  verified_badge: '✔', og_badge: '📜', artist_badge: '🎨', chess_badge: '♟', builder_badge: '🛠', lucky_badge: '🍀',
  premium_star_badge: '⭐', owner_fan_badge: '👑', gamer_badge: '🎮', music_badge: '🎵', rocket_badge: '🚀', flame_badge: '🔥', heart_badge: '❤',
};

const cache = new Map();
const pending = new Set();
const waiters = new Set();
let timer = null;
let failedUntil = 0;

function set(node, name, value) {
  if (value) node.setAttribute(name, value);
  else node.removeAttribute(name);
}

/** Applies a user's loadout to a name element and (optionally) their message row. */
export function decorate(userId, nameEl, rowEl) {
  if (!/^@[^:\s]+:mitch\.pro$/i.test(userId || '')) return;
  const apply = () => {
    const l = cache.get(userId);
    set(nameEl, 'data-mx-color', l && l.color);
    set(nameEl, 'data-mx-effect', l && l.chatEffect);
    set(nameEl, 'data-mx-badge', l && BADGES[l.badge]);
    if (rowEl) set(rowEl, 'data-mx-profile', l && l.profileEffect);
  };
  if (cache.has(userId)) { apply(); return; }
  waiters.add({ userId, apply });
  pending.add(userId);
  if (!timer) timer = setTimeout(flush, 200);
}

function rememberTheme(theme) {
  try {
    const secure = location.protocol === 'https:' ? '; Secure' : '';
    document.cookie = `shop_theme=${encodeURIComponent(theme || '')}; Path=/; Max-Age=31536000; SameSite=Lax${secure}`;
  } catch (_) { /* cookies blocked */ }
}

async function flush() {
  timer = null;
  if (Date.now() < failedUntil) { timer = setTimeout(flush, 5000); return; }
  const ids = [...pending].slice(0, 100);
  ids.forEach(id => pending.delete(id));
  if (!ids.length) return;
  try {
    const res = await fetch(`/api/matrix/cosmetics?ids=${encodeURIComponent(ids.join(','))}`, { credentials: 'same-origin', cache: 'no-store' });
    if (!res.ok) throw new Error(`status ${res.status}`);
    const data = await res.json();
    const users = data.users || {};
    ids.forEach(id => cache.set(id, users[id] || null));
    if (data.me) rememberTheme(data.me.theme);
  } catch (_) {
    ids.forEach(id => pending.add(id));
    failedUntil = Date.now() + 30000;
  }
  for (const w of [...waiters]) {
    if (cache.has(w.userId)) { waiters.delete(w); if (w.apply) w.apply(); }
  }
  if (pending.size && !timer) timer = setTimeout(flush, 250);
}
