//! Site-wide off switches set through the environment. See `docs/site-flags.md`.
//!
//! | Variable | Effect |
//! | --- | --- |
//! | `NO_SCHOOL_BRANDING` | Woodcreek / RJUHSD pages, assets and links are gone from every host *except* rjuhsd.school (and its mirrors), which is unaffected. |
//! | `DISABLE_VMS` | Virtual machines are off: every VM API, page and nav link. |
//! | `NO_BYPASS` | Everything that works around a school filter or exists to hide the site: stealth launcher (`/ab`, the homepage private-window toggle), proxy (`/prox`), panic page, tab cloaker, games and the game portal, the casino. Also turns VMs off. |
//!
//! Accepted truthy values: `1`, `true`, `yes`, `on` (case-insensitive).

fn flag(name: &str) -> bool {
    matches!(
        std::env::var(name)
            .unwrap_or_default()
            .trim()
            .to_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// `NO_SCHOOL_BRANDING`: hide Woodcreek/RJUHSD branding off the school host.
pub fn no_school_branding() -> bool {
    flag("NO_SCHOOL_BRANDING")
}

/// `NO_BYPASS`: filter-bypass and hiding tools, plus games, are off everywhere.
pub fn no_bypass() -> bool {
    flag("NO_BYPASS")
}

/// `DISABLE_VMS` (also implied by `NO_BYPASS`): virtual machines are off.
pub fn vms_disabled() -> bool {
    flag("DISABLE_VMS") || no_bypass()
}

/// Path prefixes (exact or followed by `/`) that only exist for the school
/// brand. Not served on other hosts when `NO_SCHOOL_BRANDING` is on.
const SCHOOL_PATHS: &[&str] = &[
    "/rjuhsd",
    "/rjuhsd-assets",
    "/bell",
    "/teachers",
    "/api/teachers",
    "/public/compsci.html",
];

/// Path prefixes removed by `NO_BYPASS`: the launcher, proxy, panic and tab
/// cloaking pages, and everything game-shaped.
const BYPASS_PATHS: &[&str] = &[
    "/ab",
    "/prox",
    "/panic",
    "/tabs",
    "/games",
    "/game-portal",
    "/portal",
    "/msn-games",
    "/ttygames",
    "/report-game",
    "/casino",
    "/api/games",
    "/api/portal",
    "/api/casino",
    "/api/chess-vs",
    "/api/battleship",
    "/api/jeopardy",
    "/api/madlibs",
];

/// Path prefixes that belong to VMs.
const VM_PATHS: &[&str] = &[
    "/vms",
    "/webvm",
    "/novnc",
    "/api/vm",
    "/vnc",
    "/staff-dashboard/vms",
    "/staff-dashboard/vm-requests",
];

fn under(path: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|p| {
        path == *p
            || path
                .strip_prefix(p)
                .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('.'))
    })
}

/// Whether `path` is a school-only path that must not be served on this host.
pub fn school_path_hidden(path: &str, on_school_host: bool) -> bool {
    no_school_branding() && !on_school_host && under(path, SCHOOL_PATHS)
}

/// Whether `path` belongs to the VM feature and the feature is off.
pub fn vm_path_hidden(path: &str) -> bool {
    vms_disabled() && under(path, VM_PATHS)
}

/// Whether `path` belongs to a bypass tool or game and `NO_BYPASS` is on.
pub fn bypass_path_hidden(path: &str) -> bool {
    no_bypass() && under(path, BYPASS_PATHS)
}

/// Drops `shortcuts` whose page is switched off by a flag (for the non-school
/// host's `manifest.json`).
pub fn filter_manifest(manifest: &mut serde_json::Value) {
    if no_school_branding() {
        if let Some(desc) = manifest.get("description").and_then(|d| d.as_str()) {
            let desc = desc.replace("bell schedules, ", "");
            manifest["description"] = serde_json::Value::String(desc);
        }
    }
    if let Some(list) = manifest.get_mut("shortcuts").and_then(|v| v.as_array_mut()) {
        list.retain(|item| {
            let url = item.get("url").and_then(|u| u.as_str()).unwrap_or("");
            let path = url.split(['?', '#']).next().unwrap_or("");
            !(school_path_hidden(path, false) || vm_path_hidden(path) || bypass_path_hidden(path))
        });
    }
}

/// Classes for `<html>` that the stylesheet and `app-shell.js` key off; empty
/// when neither flag applies to this host.
pub fn html_classes(on_school_host: bool) -> String {
    let mut classes = Vec::new();
    if vms_disabled() {
        classes.push("no-vms");
    }
    if no_bypass() {
        classes.push("no-bypass");
    }
    if no_school_branding() && !on_school_host {
        classes.push("no-school-branding");
    }
    classes.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_match_needs_a_boundary() {
        assert!(under("/vms", VM_PATHS));
        assert!(under("/vms/desktop/", VM_PATHS));
        assert!(under("/api/vm/status", VM_PATHS));
        assert!(!under("/vmstuff", VM_PATHS));
        assert!(!under("/bellringer", SCHOOL_PATHS));
        assert!(under("/bell/index.html", SCHOOL_PATHS));
        assert!(under("/ab/", BYPASS_PATHS));
        assert!(under("/prox/g/1/index.html", BYPASS_PATHS));
        assert!(!under("/about", BYPASS_PATHS));
        assert!(!under("/portalx", BYPASS_PATHS));
    }
}
