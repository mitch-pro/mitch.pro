# Movies (`/proxy/movies/`)

The signed-in homepage has four equal shortcuts in `webserver/index.html`: Cloud Linux, Matrix chat, Play games, and Movies. Movies opens `/proxy/movies/`, which serves [1waves.gd](https://1waves.gd/) through `rust/crates/mitch-server/src/routes/movies.rs`. The older `/proxy/rivestream/` links redirect there. (movy.sx was tried first and dropped: its stream-source API refuses requests from servers and VPN addresses. 1waves.gd's pages, API and streams all work from the VPN.)

## What goes through the server

| Request | Upstream | Methods |
| --- | --- | --- |
| `/proxy/movies/<path>` | `https://1waves.gd/<path>` | GET, HEAD; POST under `/api/` |
| `/proxy/movies/__api/<host>/<path>` | `https://<host>/<path>` | GET, HEAD, POST |

`<host>` must be one of `db.1waves.gd` (the site's backend), `api.viduki.net` (player provider list), `wsrv.nl` (poster images) or `api.theintrodb.org`. Anything else is a 404, so this is never an open proxy. Absolute links to these hosts in pages and scripts are rewritten to this form; URLs built at runtime are caught by `movies.js`.

The embedded player (an iframe on a third-party site such as `vidy.st`) and its stream CDNs are **not** proxied yet. The page CSP blocks them (`frame-src`/`media-src` fall back to `'self'`), so playback shows nothing until the player's hosts are added and its page is rewritten. Its stream API answered 403 (Cloudflare) from the development machine even without the proxy, so this has not been verified from a VPN address.

Not proxied, and blocked by the CSP: YouTube trailer thumbnails (`i.ytimg.com`), the TMDB logo, and the site's analytics/ad scripts.

## How requests are made

Upstream requests use the `curl` binary (installed in the production image), not an in-process HTTP client. Cloudflare answers 403 to some clients on the stream endpoints; this combination is known to pass: HTTP/2, curl's TLS handshake, and a desktop-Chrome User-Agent. The proxy always sends its own fixed User-Agent (the visitor's is not forwarded: `node` and headless-browser agents get a 403, and there's no reason to pass a visitor's browser details upstream). Redirects are not followed server-side; a redirect on the same host is mapped back into the mount and the browser follows it. Response bodies that aren't rewritten (images, playlists, segments, JSON) are streamed, and the curl process is killed if the visitor goes away.

If Movies loads but something returns 403, the server log has `[movies] 1waves.gd answered 403 (cf-ray ...)`. Reproduce with `curl --proxy http://127.0.0.1:3128 --http2 -A "<a Chrome UA>" https://1waves.gd/...` from the host.

## VPN egress (movies-egress sidecar)

The VPN interface (`eth1`) exists on the **host**, not inside the webserver containers. So the webserver runs curl with `--proxy $MOVIES_EGRESS_PROXY` (default `http://host.docker.internal:3128`), and the `movies-egress` service (`egress-proxy/proxy.py`, `network_mode: host`) dials out with `SO_BINDTODEVICE` on `eth1` (`MOVIES_EGRESS_INTERFACE`), the same pinning `curl --interface` does. TLS stays end to end between curl and 1waves.gd; the sidecar only sees a CONNECT.

The sidecar listens on the host, so it is locked down: only private/loopback clients, only `CONNECT` to port 443 of `1waves.gd` and `api.theintrodb.org` (`ALLOWED_HOSTS`), capabilities dropped to `NET_RAW`, read-only filesystem. It **fails closed**: if `eth1` is missing it answers 503 (it keeps running, so it never blocks a deploy), and the webserver has no fallback to the normal connection. If the host firewall blocks Docker networks from reaching the host on port 3128, Movies shows 502/503; allow it from the Docker bridge subnets only.

Triage: webserver log `[movies] request to 1waves.gd failed: ...` means it couldn't reach the sidecar; sidecar log (`docker logs mitch-movies-egress`) shows refusals and `connect to ... via eth1 failed`. Quick check from the host: `curl --proxy http://127.0.0.1:3128 -I https://1waves.gd/`.

Without `MOVIES_EGRESS_PROXY` (e.g. local development) the webserver falls back to binding curl to a local interface named by `MOVIES_EGRESS_INTERFACE` (default `eth1`) and returns 503 if there isn't one. Setting `MOVIES_EGRESS_INTERFACE=direct` turns pinning off, for a machine that is already on a VPN (local testing); it is never the default, so production still fails closed. A malformed `MOVIES_EGRESS_PROXY` also returns 503.

- DNS lookups use the normal resolver; only the connections are bound to the VPN.

## Cookies

The site hands out a host-only pass cookie (`__Host-sv`). A proxy can't store that name under a path, so upstream cookies are namespaced: `Set-Cookie: name=value` becomes `mv_name=value; Path=/proxy/movies` in the browser, and only cookies with the `mv_` prefix are sent upstream (prefix stripped). Mitch's own cookies never go upstream.

## How the site is adapted

1waves.gd is a Next.js app built for the root of its origin. Under `/proxy/movies/` the proxy:

- rewrites root-relative `src`, `href`, `action`, `poster`, `srcset`, `imageSrcSet` and CSS `url()` values and absolute `https://1waves.gd/` links to the mount, and sets a `<base>` tag;
- points webpack's public path (`.p="/_next/"`) at the mount so Next.js code-split chunks load through the proxy, and `movies.js` prefixes `history.pushState`/`replaceState` URLs;
- keeps the old React Router `basename` patch (`rewrite_js`), which does nothing on the Next.js build;
- drops the upstream `Link` preload header (it names root-relative URLs);
- removes the Cloudflare bot-detection loader the edge injects into pages;
- injects `movies.js` first in `<head>`. It wraps `fetch`, XHR, `sendBeacon`, `setAttribute` and the `src`/`href`/`srcset`/`poster`/`action` setters so URLs built at runtime (`/api/...`, `/hls/...`) go through the mount, and it stops the PWA service worker registering. Mitch's `/presence.js` and `/api/presence/*` are left alone;
- sets a CSP with `default-src 'self' blob: data:`, so nothing but the mount can be loaded; trackers and ad loaders are blocked.

Known issue: the server HTML is rewritten but the page's embedded Next.js data is not, so React logs hydration errors (#418, #423, #425) and re-renders on the client. The site also loads `/proxy/watch_party/index.html`, which resolves to the wrong path.

If 1waves.gd ships a new build, the router patch in `rewrite_js` is the thing to check. Symptoms: pages render but show "not found" or never leave the loading state, or `/proxy/movies/...` shows up as an unmatched route. The pass step (`/api/p`) currently needs no Turnstile token; if 1waves.gd turns that on (a `cno:pass` meta appears on movie pages), playback will need a real Turnstile solve on the 1waves.gd domain and won't work through any proxy.

## Checks

Rust tests cover path resolution and the host allowlist, traversal refusal, method limits, redirect mapping, cookie namespacing (including that Mitch cookies are never forwarded), the curl command line (interface, `--proto =https`, no redirect following, header-injection refusal), response parsing, HTML/asset rewriting, the router patch and the fail-closed behavior. Beyond that, verify in a browser: the homepage, a movie page and client-side navigation inside `/proxy/movies/`, then Play. Run the usual formatting, strict Clippy and workspace tests before deploying.
