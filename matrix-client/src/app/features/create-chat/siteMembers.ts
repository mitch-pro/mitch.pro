// mitch.pro addition: the site's member search and DM opener, used by the
// New Message screen so people can find each other by site handle or name
// instead of a Matrix ID.
import { ClientEvent, MatrixClient, Room } from 'matrix-js-sdk';

/** One entry from `GET /api/members` (see docs/members.md). */
export type SiteMember = {
  handle: string;
  displayName?: string | null;
  pfp?: string | null;
  online?: boolean;
  friendStatus?: 'self' | 'friends' | 'incoming' | 'outgoing' | 'none';
};

/** The server only searches with at least this many characters. */
export const MEMBER_SEARCH_MIN = 2;

/**
 * Searches site members by handle or display name. With no query the server
 * returns only people the viewer already knows (friends, DM partners), which
 * we narrow to friends for the suggestions list.
 */
export async function searchSiteMembers(query: string, signal: AbortSignal): Promise<SiteMember[]> {
  const q = query.trim();
  const url = q ? `/api/members?q=${encodeURIComponent(q)}` : '/api/members';
  const res = await fetch(url, { credentials: 'include', cache: 'no-store', signal });
  if (res.status === 401) throw new Error('Sign in to the site to search for people.');
  if (!res.ok) throw new Error('Could not search for people. Try again.');
  const data = (await res.json()) as { members?: SiteMember[] };
  const members = (data.members ?? []).filter((m) => m.handle && m.friendStatus !== 'self');
  return q ? members : members.filter((m) => m.friendStatus === 'friends');
}

const waitForRoom = (mx: MatrixClient, roomId: string, timeoutMs: number): Promise<void> =>
  new Promise((resolve) => {
    if (mx.getRoom(roomId)) {
      resolve();
      return;
    }
    const cleanup: { stop?: () => void } = {};
    const onRoom = (room: Room) => {
      if (room.roomId === roomId) cleanup.stop?.();
    };
    const timer = setTimeout(() => cleanup.stop?.(), timeoutMs);
    cleanup.stop = () => {
      clearTimeout(timer);
      mx.removeListener(ClientEvent.Room, onRoom);
      resolve();
    };
    mx.on(ClientEvent.Room, onRoom);
  });

/**
 * Opens (finds or creates) the encrypted DM with a site member through
 * `POST /api/matrix/dm`, the same endpoint the Friends and People pages use.
 * Resolves with the room ID once the room has synced (or after a short wait).
 */
export async function openSiteDirectMessage(mx: MatrixClient, handle: string): Promise<string> {
  const res = await fetch('/api/matrix/dm', {
    method: 'POST',
    credentials: 'same-origin',
    headers: {
      'Content-Type': 'application/json',
      Authorization: `Bearer ${mx.getAccessToken() ?? ''}`,
      'X-Mitch-Requested-With': '1',
    },
    body: JSON.stringify({ recipient: handle }),
    signal: AbortSignal.timeout(45000),
  });
  const data = (await res.json().catch(() => ({}))) as { roomId?: string; error?: string };
  if (!res.ok || !data.roomId) {
    throw new Error(data.error || 'Could not open this conversation.');
  }
  await waitForRoom(mx, data.roomId, 10000);
  return data.roomId;
}
