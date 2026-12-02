# Personal data

What the site keeps about people, why, and for how long. The default is to
collect less: if a feature doesn't need a piece of data to work, it isn't
stored. When code stops storing something, the data older versions wrote is
deleted too — `mitch_lib::privacy::run_startup_cleanup` runs on every server
start and removes it (every step is idempotent).

## Not kept

- **Browsing history.** No record of which pages an account opens, request
  paths tied to an account, referrers or query strings. (The edge access log
  below records path + IP, not linked to an account.) The per-ping session
  log (`sessions.json`) and the admin views built on it are gone.
- **IP addresses tied to accounts.** No "last known IP", no IP or user agent
  on login sessions, no IP in cheat logs, staff action logs or application
  logs. The app's own rate limiter keys by IP in memory only (cleared within an
  hour, gone on restart). IPs do exist in the infrastructure logs below.
- **Presence.** Online/offline, current page, activity ("Chatting in Matrix"),
  and per-tab state live in server memory only. After a restart everyone shows
  as offline until they're seen again. See [presence.md](presence.md).
- **Login activity times.** Login sessions (`auth_sessions` table) store
  creation and expiry only, not a last-used time, IP or user agent.
- **Search queries.** The old search log and its admin endpoint are removed.
- **Who rated a teacher.** Teacher ratings and notes store no account, session or
  exact time, only a keyed hash per (account, teacher) to stop repeats. See
  [rate-my-teacher.md](rate-my-teacher.md).
- **Third-party trackers.** No analytics, ad or social scripts on site pages.
  The vendored Cookie Clicker page ships with its upstream AdSense, Facebook
  Pixel, Playsaurus ads and cookie banner switched off (`THIRD_PARTY=false`).
  reCAPTCHA verification doesn't forward the visitor's IP to Google.

## Kept, and why

| Data | Where | Why | How long |
| --- | --- | --- | --- |
| Last active **day** | `user_stats.last_active_at` (start of the UTC day) | Premium expires after 7 days of inactivity | Until the account is deleted |
| Explicit network bans | `banned_ips` — keyed HMAC of the address, never the raw IP | Ban enforcement | Until unbanned |
| Support ticket IP hash | `support_tickets.ip_hash` (keyed HMAC) | Hourly per-IP limit on opening tickets | Cleared after 1 day |
| Anti-cheat flags | `cheat_logs` table (account, game, reason) | Moderation | 90 days, newest 1,000 |
| Staff actions | `admin_actions` table (actor, action, parameters, time) | Audit trail of every moderation and admin action | Kept |
| Login sessions | `auth_sessions` table (hashed token, account, generation, created, expires) | Staying signed in | Until expiry or sign-out |
| Admin access to a VM | `vm_admin_access_grants` (VM, owner, granted, expires) | The VM owner's consent ([vm-access.md](vm-access.md)) | 24 hours |
| VM audit log | `vm_audit_logs` | VM security and abuse reports | 180 days |
| VM usage samples | `vm_usage_samples` | Daily VM time limits and usage charts | 30 days |
| Application logs | `app_logs` | Debugging; no IPs, user agents or account-linked paths ([system-logs.md](system-logs.md)) | 30 days |
| Aggregate game plays | `global_game_stats.json` | Popular games list; counts per game, no account | Kept |
| Per-account playtime counters | `user_stats.playtime` (count per category) | Profile stats | Until the account is deleted |
| Music playlists, library and quota | `music_playlists`, `music_playlist_tracks`, `music_favorites` | What the user chose to keep; the saved-audio quota is computed from them, nothing is stored per listen ([music.md](music.md)) | Until the user removes them or the account is deleted |
| Block profile lookups | `profile_privacy` (account, on) | The account's choice to hide its profile from everyone but staff ([members.md](members.md)) | Until turned off or the account is deleted |
| Jellyfin access | `jellyfin_access` (account, granting owner, time) | Who the owner allowed to use the Jellyfin page ([jellyfin.md](jellyfin.md)) | Until the owner removes it or the account is deleted |
| Jellyfin sign-in | `jellyfin_accounts` | The Jellyfin access token (sealed with the master key), Jellyfin user id and name, and this site's device id for that user, so the server can call Jellyfin for them. Watch history and resume points stay in Jellyfin; nothing about viewing is stored here ([jellyfin.md](jellyfin.md)) | Until the user signs out, Jellyfin revokes the token, or the account is deleted |
| Saved Jellyfin password | `jellyfin_credentials` (mode, Jellyfin username, encrypted password) | The user's choice at sign-in: sealed with the master key so the server can renew sessions, or encrypted under the user's own passphrase (not readable by the server), or not stored at all ([jellyfin.md](jellyfin.md)) | Until the user changes the choice, forgets it, signs out, loses access, or the account is deleted |
| Seerr session | `seerr_sessions` (sealed session cookie, Seerr user id) | Making requests in Seerr for the user. Requests themselves live in Seerr | Until sign-out, Seerr expires it (30 days), access is revoked, or the account is deleted |
| Saved song audio | `music_audio_files` plus the audio store (no account on the file) | Plays kept songs without a YouTube lookup | Deleted within minutes once no one keeps the song |
| Edge access log | Caddy access log on the reverse-proxy VM (outside this repo); covers every site behind it, not only mitch.pro | Abuse detection (CrowdSec). Fields: client IP, method, host, path without query, protocol, status, size, duration. No request/response headers, TLS details, source port or query string | 10 MiB × 5 files, rotated files purged after 24h by a systemd timer |
| Abuse-detection records | CrowdSec database on the edge VM (outside this repo) | Alerts and ban/captcha decisions: IP, country/AS, scenario, host, path, status, method | 7 days (`max_age: 7d`; the ban ladder counts decisions over 168h). Bans 10 min to 7 days |
| Captcha pass | `crowdsec_captcha_cookie` browser cookie set by the edge, nothing kept server-side | Skip the captcha after passing it | 6 hours |
| Admin unlock | `mitch_admin_unlock` cookie, nothing stored on the server | One passphrase entry for several hours instead of per page ([admin-panel.md](admin-panel.md)) | 8 hours, or until lock/logout/passphrase change |

## Infrastructure outside this repo

The app writes no IPs, but the edge in front of it does (HAProxy + CrowdSec,
then Caddy). Those configs live on the VMs, not here. When the edge logging
changes (fields, retention, a log shipper such as Loki receiving a copy),
update the table above and the policy page.

## Public policy page

`webserver/privacy/index.html` is the policy members read. It must say what this
document says: when an entry in "Not kept" or "Kept, and why" changes, change the
page in the same commit, including its "Last updated" date. It also names the
outside services a browser or the server contacts (email delivery,
reCAPTCHA, Google Fonts, Open-Meteo); add a new one there before shipping it.

## Who can see what

- Other members see whether someone is online. Current page/activity and how
  recently they interacted are shown only to the member, their friends, and
  admins — and only when the member turned on **Share activity** (off by
  default). **Hide online** hides them from everyone, including admins. Both
  are enforced in the server's presence resolver, not just the UI.
- The "N online" count (public site status and the admin "Active Users"
  card) counts every connected account, including hide-online members. It's
  a number only: no list of who is online is shown to staff.
- A member's VM is opened only by them and the site owner, unless they allow
  admins in ([vm-access.md](vm-access.md)).
- Staff never see raw IP addresses through the site: none are stored where a
  staff view could read them. The edge access log and CrowdSec database hold
  raw IPs and are readable only with shell access to the infrastructure VMs.

## Adding something new

Before storing data about a person, answer: what feature breaks without it,
what's the coarsest form that still works (a day instead of a timestamp, a
keyed hash instead of an IP, a count instead of a list), and when it gets
deleted. Write that down in the table above in the same change. Presence and
current-page data must never be persisted (AGENTS.md, "Privacy and telemetry").

## Validation

`cargo test -p mitch-server --test privacy` starts a local server, sends a
signed-in request with a forwarded IP, a ping and a presence report, then
checks that neither the IP nor the page appears anywhere in the database or the
data directory. It also seeds the retired files and checks the startup cleanup
removes them while an explicit network ban still works.
`mitch_lib::privacy` has a unit test for each cleanup step.

## Account deletion

Deleting an account is immediate and covers the account's rows, JSON-document entries, computer and
Matrix messages; see [account-deletion.md](account-deletion.md). Bans and a keyed hash used to stop
re-registration reward loops are the only things kept.
