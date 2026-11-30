# Jellyfin (`/jellyfin/`)

A Jellyfin client built into the site. Users the owner has granted access sign
in with their own Jellyfin account, then browse, search, see their watch history and stream, all
through this server. The browser never talks to Jellyfin.

Code: `rust/crates/mitch-lib/src/jellyfin.rs` (table, credential handoff, pure
helpers), `rust/crates/mitch-server/src/routes/jellyfin.rs` (API),
`webserver/jellyfin/` (page).

## Who can use it

Only accounts in `jellyfin_access`, plus owners (always allowed). The owner
manages the list on the staff dashboard: People → Jellyfin access
(`GET/POST /api/admin/jellyfin-access`, owner only, a sensitive action so it
needs the passphrase; grants and revokes go to the admin log). The list takes an
email or username.

For everyone else the feature doesn't exist: `/jellyfin/` (page and assets) is a
404 (`handler.rs`, `viewer_has_access`), every `/api/jellyfin/*` endpoint
answers 404 `no_access`, and the nav links aren't shown. The homepage list and
the mobile menu add the link only when `GET /api/jellyfin/status` answers 200.

Revoking access also deletes the account's stored Jellyfin sign-in and revokes
its token at Jellyfin in the background.

`jellyfin_access` columns: `email` (primary key), `granted_by_email`,
`granted_at`. The row follows an email change and is erased with the account;
`granted_by_email` is a staff record and is kept.

## Configuration

`JELLYFIN_URL` names the Jellyfin server, e.g. `https://jellyfin.example.com`
(an `http(s)` origin, optionally with a path prefix; no credentials or query).
Nothing about the server is hardcoded. It is passed through to the webserver
containers in `docker-compose.yml`. Unset, every endpoint answers 503
`not_configured` and the page says Jellyfin isn't set up.

Each sign-in records the server URL it was made against. If `JELLYFIN_URL`
changes, existing sign-ins no longer match and are dropped the next time they
are used, so users sign in again against the new server.

## Signing in

1. The page fetches `GET /api/jellyfin/key`: this process's ECDH P-256 public
   key, its id (`kid`) and the server time.
2. It generates a one-off ECDH key, derives an AES-256-GCM key with
   HKDF-SHA256 (salt `mitch.pro jellyfin credentials v1`, info = `kid`), and
   encrypts `{username, password, ts}` with additional data `jellyfin-link-v1`.
   Everything is WebCrypto; nothing is sent in the clear.
3. `POST /api/jellyfin/link` with `{kid, epk, iv, ct}`. The server decrypts it
   (`TransportKey::open_credentials`), refuses a `ts` more than 5 minutes off
   the server clock, and signs in to Jellyfin (`/Users/AuthenticateByName`)
   with a fresh device id.
4. It stores the returned access token, sealed, and drops the password.

So the password is readable only inside the app process: not by the upstream
nginx that terminates TLS, not in request logs, not in the database. The server
key lives in memory only and is new on every start. During a blue/green deploy
the key can belong to the other instance; the server answers 409 `key_changed`
and the page fetches the key again and retries once.

Sign-in attempts are limited to 8 per account per 10 minutes. Wrong
credentials answer 403 `bad_credentials`.

## What is stored

`jellyfin_accounts`, one row per account: `server_url`, `jellyfin_user_id`,
`jellyfin_username`, `device_id`, `token_sealed`, `created_at`. The token is
sealed with the master key (`KeyRing::seal`, purpose `jellyfin-token-v1`,
context = the device id, so the row can follow an email change). A row that
can't be decrypted counts as signed out.

Watch history, resume points and watched flags are Jellyfin's: the server
reports playback to Jellyfin like any other client. This site stores nothing
about what anyone watches and logs no item ids.

The row moves with an email change (`account_email.rs`) and is erased with the
account (`account_deletion.rs`). Account deletion does not revoke the token at
Jellyfin; it expires there on Jellyfin's terms or can be removed under
Jellyfin's Dashboard → Devices (device name `mitch.pro`).

Signing out (`POST unlink`) revokes the token at Jellyfin
(`/Sessions/Logout`) and deletes the row. Signing in again revokes the
previous token. Whenever Jellyfin answers 401 (token revoked, password
changed, user deleted), the row is deleted and the page shows the sign-in form.

## API

All under `/api/jellyfin/`, all need a site login. Everything except
`status`, `key` and `link` also needs a Jellyfin sign-in (403 `not_linked`
otherwise). POSTs go through the site's normal CSRF check
(`X-Mitch-Requested-With`). The full table is at the top of
`routes/jellyfin.rs`.

Responses carry only what the page shows (`slim_item`): ids, names, years,
ratings, overview (HTML stripped to text), genres, image ids and the user's
progress. Server paths and other Jellyfin internals are dropped.

## Streaming

`POST play {id, audio?}` asks Jellyfin for `PlaybackInfo` with a device
profile that accepts only H.264/AAC in HLS, with direct play and direct stream
off, so Jellyfin always returns an HLS URL. Stream copy is allowed, so a file
that is already H.264/AAC is remuxed, not re-encoded. The page gets
`/api/jellyfin/hls/<id>/master.m3u8?...` plus the audio and text-subtitle
tracks.

`GET hls/<id>/<file>` proxies only `master.m3u8`, `main.m3u8` and
`hls1/<playlist>/<n>.(ts|mp4|m4s)` to `JELLYFIN_URL/videos/<id>/...`. The token
goes upstream in the `Authorization` header, never in a URL; the query string
has any token parameters removed and `DeviceId` pinned to the user's own.
Playlists come back with any absolute or root-relative URI removed, so every
segment request returns through this server. Segments are streamed, not
buffered.

The page plays the stream with hls.js (cdnjs, pinned with SRI), or natively on
Safari. Changing the audio track restarts the stream at the same position.
Text subtitles come from `GET subs/<id>/<source>/<index>.vtt`; image-based
subtitles (PGS, VobSub) aren't offered.

Subtitles are cleaned before they reach the player (`clean_vtt`). Jellyfin
converts ASS subtitles (most anime) to WebVTT cue by cue, so each layer of a
sign (outline, shadow, text) becomes a separate cue with the same text and
time, and an animated sign becomes one cue per few frames. The browser stacks
same-time cues on separate rows, so a sign showed twice with a gap. The cleaner
merges cues with the same text and settings that overlap or follow on within
50 ms, drops leftover override tags and vector drawings, and drops empty cues
(on a typical episode, 971 cues become 345). Sign translations still appear
with the dialogue rather than at the sign, since WebVTT has no styling or free
positioning; that would need a libass renderer in the browser.

Playback is reported with `POST progress`: `start` when it begins, `progress`
every 10 s and on pause/seek, `stop` on close, end or leaving the page (sent
with `keepalive`). `stop` also tells Jellyfin to end the transcode for that
play session. Jellyfin applies its own rules to these: a position under its
minimum resume percentage (5% by default) isn't saved as a resume point, and
one past its maximum (90%) marks the item watched.

## Page

`/jellyfin/` uses the shared masthead and theme tokens. Home shows Continue
watching, Next up, Recently added and the libraries; Libraries and folders are
paged grids with sorting; History lists watched items newest first; search
covers movies, shows and episodes. An item opens a dialog with Play / Resume /
Mark watched, and for a series, its seasons and episodes. The player is a
modal dialog so it sits above the site's own overlays. All Jellyfin metadata is
inserted as text, never HTML.

## Checks

`tests/jellyfin_access.rs` runs the real server and checks the access gate:
404 for page and API without a grant, owners allowed, only the owner can
grant/revoke, revoking removes the sign-in, and both are logged.
`cargo test -p mitch-lib jellyfin` covers access grants and the URL validation, token sealing,
the credential handoff (round trip, wrong key, tampering, age), HKDF against
RFC 5869, item-id and HLS-path allowlists, query sanitizing, playlist
sanitizing, HTML stripping and `slim_item`. Beyond that, test in a browser
against a real server: sign in, browse, play, seek far in, close, and check the
resume point and History.

Local testing: `MITCH_DEV=1 JELLYFIN_URL=https://<server> cargo run -p mitch-server`.
