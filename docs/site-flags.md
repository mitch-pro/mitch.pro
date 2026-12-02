# Site flags

Environment variables that switch whole features off. Truthy values: `1`, `true`,
`yes`, `on`. Code: `rust/crates/mitch-server/src/flags.rs`.

| Variable | Effect |
| --- | --- |
| `NO_SCHOOL_BRANDING` | Removes Woodcreek / RJUHSD branding from every host **except** rjuhsd.school and its mirrors, which are unaffected. |
| `DISABLE_VMS` | Turns virtual machines off for everyone. |
| `NO_BYPASS` | Removes filter-bypass and hiding tools and games on every host: stealth launcher (`/ab`, the homepage Private window toggle), proxy (`/prox`), `/panic`, `/tabs`, `/games`, `/game-portal`, `/portal`, `/msn-games`, `/ttygames`, `/report-game`, `/casino`, and the matching `/api/games`, `/api/portal`, `/api/casino`, `/api/chess-vs`, `/api/battleship`, `/api/jeopardy`, `/api/madlibs`. Implies `DISABLE_VMS`. |

`NO_SCHOOL_BRANDING` also removes the school support address from outgoing emails and
rejects sign-ups with district addresses (`rjuhsd.us` and subdomains such as
`student.rjuhsd.us`) at `/api/signup`. The sign-up page shows the response's `messageHtml`
(a fixed string with `<b>school accounts</b>`). Existing accounts are not touched, and
the check is only in `/api/signup`; verifying a pending code needs a signup that already passed.

Set them wherever the other secrets live (Infisical). `docker-compose.yml` passes only the
variables it names, so a new flag must also be listed under both `webserver-blue` and
`webserver-green`. Containers read the flags at start, so a change takes effect on the next
deploy or restart. `HIDE_VM_FEATURES` is older and only hides a few VM links; `DISABLE_VMS`
also blocks the pages and APIs.

## How they work

- **Server (`handler.rs`)**: paths of a disabled feature return 404, as if they did not
  exist (JSON `{"error":"Not found."}` under `/api/`). Checked before routing, so it
  covers the websocket upgrade too.
  - `NO_SCHOOL_BRANDING` (off the school host only): `/rjuhsd`, `/rjuhsd-assets`, `/bell`,
    `/teachers`, `/api/teachers`, `/public/compsci.html`.
  - `DISABLE_VMS`: `/vms`, `/webvm`, `/novnc`, `/vnc`, `/api/vm`, `/staff-dashboard/vms`,
    `/staff-dashboard/vm-requests`.
- **Pages**: `inject_flag_classes` adds `no-vms` / `no-bypass` / `no-school-branding` to `<html>`.
  `app.css` hides matching links and cards, and `app-shell.js` drops the nav items.
- **Copy**: `[[school]]…[[/school]]` in a page marks school-only text (works in `<title>`
  and attributes). It is removed with `NO_SCHOOL_BRANDING`, otherwise only the markers go.
  Used in `index-sales.html`.
- The classes are only added to pages that go through the HTML injection pipeline.

Adding a path to hide: add it to the lists in `flags.rs`; add a selector to the
`html.no-…` block at the end of `app.css` if there are links to it.

Not covered: VM-related background workers still run, and `manifest.json` still lists
the Bell Schedule shortcut.
