# Matrix chat client (`matrix-client/`)

The chat app at `/matrix/` is [Cinny](https://github.com/cinnyapp/cinny)
v4.12.6 (AGPL-3.0) with site changes. Its source lives in `matrix-client/`;
the built output is committed in `webserver/matrix/`, which is what the server
serves. Change the source and rebuild; never edit the minified bundles in
`webserver/matrix/assets/` by hand.

## Building

```bash
cd matrix-client
npm ci            # also applies patches/ via patch-package (postinstall)
npm run build:site
```

`build:site` (`scripts/build-site.mjs`) runs `vite build` and installs the
result into `webserver/matrix/`:

- replaces `assets/` (hashed bundles, fonts, wasm, sounds) and writes a `.gz`
  next to each `.js`/`.css`/`.wasm`/`.ttf` (the static file server prefers it);
- copies `sw.js`, `pdf.worker.min.js` (+ `.gz`), `public/locales/` and
  `public/android/`;
- updates the main bundle and stylesheet references in `webserver/matrix/index.html`.

Everything else in `webserver/matrix/` belongs to the site and is not touched
by the build: `index.html` (custom loader, session recovery and the `?dm=`
opener), `config.json`, `manifest.json`, `public/element-call/` (the site's own
call client), and the scripts `e2ee-backup.js`, `media-auth.js`,
`music-share.js`, `cosmetics.js`, `dom-guard.js`, `matrix-galaxy.css`.

Bundle filenames are content hashes, so a changed bundle always gets a new
name and browsers never mix a cached old chunk with a new one.

Commit the source change and the rebuilt `webserver/matrix/` together.

`npm run typecheck` reports about 790 errors on unmodified upstream v4.12.6
too (its TypeScript version can't read matrix-js-sdk's export maps); the Vite
build doesn't type-check. Run `npx eslint` on files you change.

## Site changes to Cinny

Every change in `src/` is marked with a `mitch.pro:` comment. Diff against the
upstream import commit (`git log -- matrix-client`, first commit) to see them all.

| Where | Change |
| :--- | :--- |
| `build.config.ts` | `base: '/matrix/'` |
| `package.json` | drops the husky `prepare` script; adds `patch-package` postinstall and `build:site` |
| `pages/client/AutoDiscovery.tsx` | adds the homeserver's `/livekit` focus when well-known discovery has no `rtc_foci`, so the call button stays on filtered networks |
| `hooks/usePowerLevels.ts` | MatrixRTC call state events need power 0 in the client's permission check (the homeserver still enforces real power levels) |
| `utils/rtc.ts` | WebRTC is always reported as supported |
| `client/initMatrix.ts` | exposes the client as `window.__mxClient` for the site scripts |
| `utils/matrix-crypto.ts` | every device counts as verified (no "unverified device" warnings) |
| `components/report-room-prompt/` | Report Chat dialog: Matrix `reportRoom` + `POST /api/matrix/report-room`, optional leave |
| `features/room-nav/RoomNavItem.tsx`, `pages/client/inbox/Invites.tsx` | Report Chat in the room menu; Report on invites |
| `features/room/RoomInput.tsx` | formatting toggle is a "more" button, no separate sticker button, aria-labels |
| `pages/client/sidebar/SiteHomeTab.tsx` | sidebar button back to the site home page |
| `features/create-chat/`, `pages/client/direct/` | New Message: find people by site handle or name, open the DM through `POST /api/matrix/dm` (see below) |
| `create-room/CreateRoom.tsx`, `create-chat/CreateChat.tsx` | plain-language encryption description |
| `components/editor/utils.ts` | mention autocomplete also stops at an empty character |

### Starting a DM

Direct Messages → New Message (also the + in the Direct Messages header)
shows the viewer's friends, and searches site members by handle or display
name once two characters are typed (`GET /api/members`). Picking someone
opens the conversation through `POST /api/matrix/dm`, the same endpoint the
Friends and People pages use via `/matrix/?dm=<handle>`. The server finds the
existing DM or creates an encrypted one, so nobody needs a Matrix ID. The
client then waits up to 10 s for the room to sync before opening it. Typing a
full `@user:server` ID still uses Cinny's own room creation, with the
encryption switch. Code: `features/create-chat/` (`siteMembers.ts` holds the
two API calls).

### matrix-js-sdk patch (`patches/matrix-js-sdk+41.7.0.patch`)

These change end-to-end encryption behaviour. Keep them in sync with
`docs/matrix-e2ee.md`.

- Room keys are shared with every device of every member, verified or not
  (`deviceBasedStrategy(false, false)`), and history is shared even when this
  device isn't cross-signed.
- A room's session rotates on any membership change by someone else and in
  every room whenever device lists change, so new devices get the next keys.
- Room key requests and forwarding are off, so devices never send old keys to
  each other; old history comes only from the passphrase-protected backup.
- The device marks itself locally trusted; `window.__mxCrypto`/`window.__mxOlm`
  are exposed for `e2ee-backup.js`.
- `VerificationMethod` is inlined in the crypto modules: the crypto chunk
  imports it from the main chunk in a cycle, where it can be undefined.
- A second matrix-js-sdk entrypoint logs a warning instead of throwing.

To change it, edit the files under `node_modules/matrix-js-sdk/lib/` and run
`npx patch-package matrix-js-sdk`.

## Upgrading Cinny

1. Replace `matrix-client/` with the new upstream tag (keep `patches/`,
   `scripts/build-site.mjs` and the site changes listed above), commit that.
2. Reapply the site changes; regenerate the sdk patch if matrix-js-sdk moved.
3. `npm run build:site`, test `/matrix/` (login, DM, call, report), commit.
