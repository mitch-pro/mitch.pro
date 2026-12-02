// Signs this browser in to chat with the site account (no Matrix password).
//
// The server's /api/matrix/sso-login logs in (or registers) the account's
// Matrix user with a password derived server-side and returns an access token.
// This client keeps its own device, separate from the old /matrix/ client's:
// two clients can't share one Matrix device because each has its own crypto
// store, and the homeserver only accepts one set of identity keys per device.
// Keys move between them with the backup or the device-transfer flow.

import { local } from './util.js';

const K = { token: 'mitch_chat_token', user: 'mitch_chat_user', device: 'mitch_chat_device' };

export function storedSession() {
  return { token: local.get(K.token) || '', userId: local.get(K.user) || '', deviceId: local.get(K.device) || '' };
}

export function clearSession() {
  local.del(K.token);
  local.del(K.user);
  local.del(K.device);
}

function save(data) {
  local.set(K.token, data.access_token);
  local.set(K.user, data.user_id);
  local.set(K.device, data.device_id);
}

async function whoami(token) {
  try {
    const res = await fetch('/_matrix/client/v3/account/whoami', {
      headers: { Authorization: `Bearer ${token}` }, cache: 'no-store', credentials: 'same-origin',
    });
    return res.ok ? await res.json() : null;
  } catch (_) {
    return null;
  }
}

/**
 * Resolves to one of:
 *   { state: 'ok', token, userId, deviceId, status, previous }
 *   { state: 'signed-out' } | { state: 'approval', message } | { state: 'banned' } | { state: 'error', message }
 * `previous` is the device this browser had for another account, whose crypto
 * store the caller should delete.
 */
export async function signIn() {
  const run = () => signInLocked();
  if (navigator.locks && navigator.locks.request) return navigator.locks.request('mitch-chat-session', run);
  return run();
}

async function signInLocked() {
  let status;
  try {
    const res = await fetch('/api/matrix/sso-status', { credentials: 'same-origin', cache: 'no-store' });
    status = res.ok ? await res.json() : { authenticated: false };
  } catch (_) {
    return { state: 'error', message: 'Couldn\'t reach the server.' };
  }
  const stored = storedSession();
  let previous = null;

  if (stored.token && (!status.authenticated || stored.userId === status.user_id)) {
    const who = await whoami(stored.token);
    if (who && who.user_id === stored.userId && who.device_id === stored.deviceId) {
      return { state: 'ok', ...stored, status };
    }
  }
  if (stored.userId && status.authenticated && stored.userId !== status.user_id) {
    previous = { userId: stored.userId, deviceId: stored.deviceId };
  }
  const reuseDevice = status.authenticated && stored.userId === status.user_id ? stored.deviceId : '';
  if (!status.authenticated) return { state: 'signed-out' };

  let res;
  try {
    res = await fetch('/api/matrix/sso-login', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'X-Mitch-Requested-With': '1' },
      credentials: 'same-origin',
      body: JSON.stringify(reuseDevice ? { device_id: reuseDevice } : {}),
    });
  } catch (_) {
    return { state: 'error', message: 'Couldn\'t reach the server.' };
  }
  const data = await res.json().catch(() => ({}));
  if (res.status === 403 && data.needsApproval) return { state: 'approval', message: data.error };
  if (res.status === 403 && data.banned) return { state: 'banned' };
  if (res.status === 401) return { state: 'signed-out' };
  if (!res.ok || !data.access_token) return { state: 'error', message: data.error || 'Couldn\'t sign in to chat.' };
  if (stored.deviceId && stored.deviceId !== data.device_id && stored.userId === data.user_id) {
    previous = { userId: stored.userId, deviceId: stored.deviceId };
  }
  save(data);
  return { state: 'ok', token: data.access_token, userId: data.user_id, deviceId: data.device_id, status, previous };
}
