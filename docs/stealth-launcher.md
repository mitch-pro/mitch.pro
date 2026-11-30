# Stealth launcher

The stealth launcher opens a site page or game inside a plain, blank window that
holds a single full-page iframe of the target. The wrapper window shows the
title "New Tab" and the Chrome favicon, so the tab/window looks like a fresh new
tab rather than mitch.pro.

There are two entry points:

- **Homepage "Private window" toggle** (`#abToggle` in `webserver/index.html`).
  While it is on, `launchSite()` and a document-wide click handler route every
  link and game launch through `openStealth()` instead of navigating in place.
- **`/ab/`** (`webserver/ab/index.html`) — a standalone launcher with a URL
  builder. Its "Open" button launches a single target; a `?url1=…&url2=…` query
  (up to five) auto-launches a batch on load.

## How a target is opened

`openStealth()` → `openPipWindow()` prefers a **Document Picture-in-Picture**
window and falls back to an **about:blank popup**:

1. **Document PiP** (`documentPictureInPicture.requestWindow({ width, height })`).
   A separate, always-on-top OS window, floating free of the tab strip. The API
   exists only on recent desktop Chrome/Edge and must be requested inside a user
   gesture, so `requestWindow()` is always called synchronously from a click.
   Only one PiP window can exist at a time.
2. **about:blank popup** (`window.open('', '_blank', …)`). Used when the PiP API
   is missing (Firefox, Safari, older Chrome), when the request throws or is
   rejected (no user activation, or a PiP window is already open), and for the
   `/ab/` multi-URL batch, which needs several windows at once and so cannot use
   single-window PiP.

Both paths fill the blank document the same way (`fillLauncherDoc` in `/ab/`; the
inline builders in `index.html`): title "New Tab", Chrome favicon, a black
full-bleed `<iframe>` pointing at the absolute target URL. The iframe is built so
the URL is never spliced into an HTML string.

## Companion widget

`companion-widget.js` normally refuses to render inside an iframe, but makes an
exception for the launcher: when `window.top` is an `about:blank` document whose
body holds exactly one iframe, the iframe *is* the whole visible window, so the
companion renders in it. A Document PiP window's document is also `about:blank`
with a single iframe, so the same check covers both wrapper types with no extra
code.

## Scope of the disguise

The wrapper only changes what the **local tab/window** looks like (title,
favicon, and — with PiP — a separate floating window). It does not change what a
monitoring extension records server-side: the iframe's real URL is still visible
to anything that enumerates frames, and content scripts still inject into the
iframe. See the independent write-up at `goguardian.mitch.pro` for how a
specific extension treats about:blank wrappers. Do not describe the launcher as
hiding browsing from a network- or extension-level monitor.
