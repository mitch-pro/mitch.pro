//! Environment flags needed by more than one crate. The full list and what each
//! does is in `docs/site-flags.md`; the server-only parts live in
//! `mitch-server/src/flags.rs`.

/// Truthy values: `1`, `true`, `yes`, `on` (case-insensitive).
pub fn flag(name: &str) -> bool {
    matches!(
        std::env::var(name)
            .unwrap_or_default()
            .trim()
            .to_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// `NO_SCHOOL_BRANDING`: no Woodcreek/RJUHSD branding off the school host, no
/// school support address in emails, and no sign-ups with school accounts.
pub fn no_school_branding() -> bool {
    flag("NO_SCHOOL_BRANDING")
}

/// Whether `email` is a school district address (`rjuhsd.us` or a subdomain
/// such as `student.rjuhsd.us`).
pub fn is_school_email(email: &str) -> bool {
    is_school_domain(email.trim().rsplit('@').next().unwrap_or(""))
}

/// Whether `domain` is `rjuhsd.us` or one of its subdomains.
pub fn is_school_domain(domain: &str) -> bool {
    let domain = domain.to_lowercase();
    domain == "rjuhsd.us" || domain.ends_with(".rjuhsd.us")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn school_domains_match_the_district_domain_only() {
        assert!(is_school_domain("student.rjuhsd.us"));
        assert!(is_school_domain("RJUHSD.US"));
        assert!(!is_school_domain("mitch.pro"));
        assert!(!is_school_domain("notrjuhsd.us"));
        assert!(!is_school_domain("rjuhsd.us.example.com"));
        assert!(is_school_email("test.student1@student.rjuhsd.us"));
        assert!(!is_school_email("test1@example.com"));
    }
}
