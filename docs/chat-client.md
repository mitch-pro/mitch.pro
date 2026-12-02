# Chat client (`/chat/`)

`/chat/` is the site's own Matrix client, written to replace the Cinny build in
`/matrix/`. It talks to the same Conduit homeserver through the same gateway
(`/_matrix/`, `routes/matrix.rs`) and uses the same site sign-in. Both clients
work side by side while `/chat/` catches up; nothing links to `/chat/` yet.

There is no build step. The page loads plain ES modules from
`webserver/chat/js/`. The only third-party code is the official
`@matrix-org/matrix-sdk-crypto-wasm` package (Rust `matrix-sdk-crypto`
compiled to WebAssembly, Apache-2.0), vendored unmodified under
`webserver/chat/vendor/matrix-sdk-crypto-wasm-<version>/` by
`tools/vendor-matrix-crypto.sh`, which checks the tarball against the npm
registry's sha512 before unpacking it. All cryptography (Olm, Megolm,
cross-signing, backup keys, attachment encryption) is done by that library;
the client only moves data between it and the homeserver.

## Files

| File | What it does |
| :--- | :--- |
| `index.html`, `chat.css` | Page shell (site masthead from `app-shell.js`, theme tokens from `app.css`) and styles |
| `js/app.js` | Startup, layout, room list, room view, members, dialogs, routing (`#/room/<id>`, `?dm=<handle>`) |
| `js/session.js` | Site sign-in to Matrix (`/api/matrix/sso-status`, `/api/matrix/sso-login`) |
| `js/api.js` | Client-server API calls, retries on 429, authenticated media |
| `js/crypto.js` | Wraps the OlmMachine: sync input, outgoing requests, room key sharing, decryption, attachments |
| `js/client.js` | Sync loop, room state, sending with local echo, pagination, receipts, typing, membership |
| `js/rooms.js` | Room and timeline model, relations (edits, reactions, redactions) |
| `js/timeline.js` | Timeline rendering, media, reactions, message actions |
| `js/composer.js` | Composer: Markdown, replies, edits, uploads, GIFs, typing |
| `js/format.js` | Markdown to Matrix HTML; incoming HTML to safe DOM |
| `js/ssss.js` | Secret storage (recovery key, passphrase, AES-HMAC-SHA2 secrets) |
| `js/backup.js` | Key backup setup, restore, device transfer (see below and `matrix-e2ee.md`) |
| `js/cosmetics.js` | Shop cosmetics on names and rows (`/api/matrix/cosmetics`, styled by `/cosmetics.css`) |
| `js/ui.js`, `js/util.js` | Dialogs, notice cards, toasts; small helpers |

## Sign-in and devices

`session.js` asks `/api/matrix/sso-status` who the site user is and reuses
this browser's stored Matrix session (`mitch_chat_token`, `mitch_chat_user`,
`mitch_chat_device` in localStorage) when `whoami` still matches. Otherwise it
calls `/api/matrix/sso-login`, passing the stored device id so the same device
is reused. `/chat/` always has its own device, separate from Cinny's: each
client has its own crypto store, and the homeserver accepts only one set of
identity keys per device.

The crypto store is IndexedDB `mitch-chat-<device>::matrix-sdk-crypto`. If the
localStorage session survives but that database is gone (site data partly
cleared) and the server already has keys for the device, `Crypto.create`
throws `store-lost` and the app signs in again as a new device rather than
uploading conflicting keys. A device for another account is deleted from
IndexedDB when someone else signs in on the browser.

## Encryption

Each `/sync` response goes to `OlmMachine.receiveSyncChanges` (to-device
events, device list changes, one-time key counts) before the room timelines
are applied, so room keys that arrive in the same sync decrypt its events.
After every sync, `processOutgoing` sends what the machine queued (key
uploads, key queries, claims, to-device messages, signatures) and uploads
new room keys to the server backup when backup is on.

Sending in an encrypted room loads the full member list, tracks those users,
claims missing Olm sessions, shares the room key (`CollectStrategy.allDevices`,
history visibility from the room) and encrypts with `encryptRoomEvent`. Key
sharing is serialized per room. The machine rotates the Megolm session itself
when a member leaves.

Events that fail to decrypt wait in a per-session list and are retried when
`registerRoomKeyUpdatedCallback` reports the key (from a sender, a transfer
or the backup). With backup on, a missing session is also fetched from the
server backup on demand.

Attachments in encrypted rooms are encrypted in the browser
(`Attachment.encrypt`) before upload and decrypted after download. All media
becomes `blob:` URLs on this origin, so `safeMime` keeps only inert types
(images, audio, video, PDF, plain text); anything else (HTML, SVG, XML) gets
`application/octet-stream` and can't run script if opened in a tab.

Incoming `formatted_body` is parsed with `DOMParser` and rebuilt from an
allowlist (`format.js`). Nothing from a message is assigned to `innerHTML`.

## Backup and device transfer

Same scheme and wire format as the Cinny add-on (`docs/matrix-e2ee.md`), so
the two clients interoperate both ways: Cinny restores a backup made here,
`/chat/` restores one made by Cinny or Element, and either client's device can
approve a transfer to the other.

One addition: a transfer from `/chat/` also carries the account's
self-signing and user-signing private keys (`cross_signing` in the first
`com.mitch.e2ee.transfer_keys` chunk, inside the Olm-encrypted message), so a
device set up by transfer can verify the account's later devices. The
receiver imports them with `importCrossSigningKeys`, which rejects keys that
don't match the published identity. The master key is only in secret
storage. Cinny ignores the field. A device that got its keys from a sender
without a self-signing key (a Cinny device set up by transfer) stays
unverified; it remembers the transfer and offers passphrase entry instead of
asking for another transfer.

## Server side

- `handler.rs`: `/chat/` (the HTML page only) goes through the same
  moderator-approval gate as `/matrix/` (`is_chat_client_page`). Unsigned
  visitors get the normal sign-in redirect.
- `alias.rs`: `/chat/` is never served under an alias prefix, like
  `/matrix/` (`is_matrix`), because the client loads its modules and the
  homeserver API from root paths.

## Not done yet

Voice calls, push notifications, threads, spaces management beyond browsing
and joining, room upgrades, sticker packs, GIF favourites, music shares,
interactive (emoji) verification and moderation tools. Until they exist the
old client stays at `/matrix/`.

## Testing

`node tests/test_chat_client.mjs` covers the pure helpers (secret-storage
crypto, recovery keys, Markdown, reply fallbacks, transfer validation,
canonical JSON, the MIME allowlist).

The full flows need a homeserver and a browser. Locally: run Conduit with
`conduit.toml` (for example `docker run -p 127.0.0.1:6167:6167 -v
$PWD/conduit.toml:/etc/conduit.toml:ro -e CONDUIT_CONFIG=/etc/conduit.toml
matrixconduit/matrix-conduit`), start the server with `MITCH_DEV=1
CONDUIT_HOST=127.0.0.1`, and open `http://localhost:8080/chat/` in more than
one browser profile. Things to check after crypto changes: an encrypted
message between two users, an encrypted upload, transfer to a new device,
restore by passphrase and by recovery key, and the same against a `/matrix/`
device.
