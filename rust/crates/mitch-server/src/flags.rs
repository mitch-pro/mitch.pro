//! Site-wide off switches set through the environment. See `docs/site-flags.md`.
//!
//! | Variable | Effect |
//! | --- | --- |
//! | `NO_SCHOOL_BRANDING` | Woodcreek / RJUHSD pages, assets and links are gone from every host *except* rjuhsd.school (and its mirrors), which is unaffected. |
//! | `DISABLE_VMS` | Virtual machines are off: every VM API, page and nav link. |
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

/// `DISABLE_VMS`: virtual machines are turned off everywhere.
pub fn vms_disabled() -> bool {
    flag("DISABLE_VMS")
}

/// Path prefixes (exact or followed by `/`) that only exist for the school
/// brand. Not served on other hosts when `NO_SCHOOL_BRANDING` is on.
const SCHOOL_PATHS: &[&str] = &["/rjuhsd", "/rjuhsd-assets", "/bell", "/public/compsci.html"];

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

/// Classes for `<html>` that the stylesheet and `app-shell.js` key off; empty
/// when neither flag applies to this host.
pub fn html_classes(on_school_host: bool) -> String {
    let mut classes = Vec::new();
    if vms_disabled() {
        classes.push("no-vms");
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
    }
}
