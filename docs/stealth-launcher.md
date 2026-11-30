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

`openStealth()` (homepage) and `openBlank()` (`/ab/`) open a blank window with
`window.open('', '_blank', …)`, then fill it via `fillStealthDoc` /
`fillLauncherDoc`: title "New Tab", Chrome favicon, and a **sandboxed `srcdoc`
wrapper frame**. If the window is popup-blocked, the homepage falls back to
navigating in place.

The wrapper is a `<iframe sandbox="…" srcdoc="…">` whose inline HTML holds the
real full-page `<iframe src="<target>">`. So the target loads two frames below
the window:

```
about:blank window
└─ <iframe sandbox srcdoc>      ← wrapper
   └─ <iframe src=target>       ← the real page
```

The target URL is HTML-escaped (`&`→`&amp;`, `"`→`&quot;`) before it goes into
the `srcdoc` string, so it is never spliced in unescaped.

Both iframes are sized with CSS only — an inline `style` (`border:0;width:100%;
height:100%;display:block`) on each element, with no `width`/`height` HTML
attributes. The wrapper document's `<style>` just resets `html,body` to full
height so the chain fills the window.

`sandbox` keeps **`allow-same-origin`** (plus `allow-scripts allow-forms
allow-popups allow-popups-to-escape-sandbox allow-modals allow-downloads
allow-pointer-lock allow-orientation-lock allow-presentation`). `allow-same-origin`
is required: sandbox flags are inherited by the inner frame, so dropping it would
force the inner mitch.pro frame into an opaque origin and sign the user out
(no cookies, no storage). With it, a same-origin target keeps its session.

## Companion widget

`companion-widget.js` normally refuses to render inside an iframe, but makes an
exception for the launcher: when `window.top` is an `about:blank` document whose
body holds exactly one iframe, that window is the launcher, so the companion
renders. Because the real page now sits one or two frames below the top, the
check climbs to `window.top` rather than requiring a direct child; a real
cross-origin embed throws on `top.document` access and is excluded.

## Scope of the disguise

The wrapper only changes what the **local tab/window** looks like (title,
favicon, and — with PiP — a separate floating window). It does not change what a
monitoring extension records server-side: the iframe's real URL is still visible
to anything that enumerates frames, and content scripts still inject into the
iframe. See the independent write-up at `goguardian.mitch.pro` for how a
specific extension treats about:blank wrappers. Do not describe the launcher as
hiding browsing from a network- or extension-level monitor.
