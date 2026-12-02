//! HTML injection pipeline — byte-faithful ports of `injectSharedHead`,
//! `recaptchaLoaderStr`, `injectReadability`, `injectBroadcast`,
//! `stripBroadcast`, and the main page-injection block (server.js
//! ~20788-21313).

/// Inject before upstream scripts so presence retains the site's fetch transport.
#[allow(clippy::expect_used)]
pub fn inject_presence(html: &str, page: Option<&str>) -> String {
    if html.contains("/presence.js") {
        return html.to_string();
    }
    let context = page
        .map(|page| {
            format!(
                " data-presence-page=\"{}\"",
                page.replace('&', "&amp;")
                    .replace('"', "&quot;")
                    .replace('<', "&lt;")
            )
        })
        .unwrap_or_default();
    let tag = format!("<script src=\"/presence.js?v=1\"{context}></script>");
    static HEAD: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let head = HEAD.get_or_init(|| regex::Regex::new(r"(?i)<head\b[^>]*>").expect("static regex"));
    if let Some(found) = head.find(html) {
        format!("{}{}{}", &html[..found.end()], tag, &html[found.end()..])
    } else {
        format!("{tag}{html}")
    }
}

/// Adds the companion widget to a page that bypasses the main injection
/// pipeline (the Matrix SPA fallback, error pages). The widget renders nothing
/// unless the viewer has enabled it, so this is safe on every page.
pub fn inject_companion(html: &str) -> String {
    if html.contains("/companion-widget.js") {
        return html.to_string();
    }
    let block = "<script src=\"/companion-widget.js?v=5\" defer></script>\n<link rel=\"stylesheet\" href=\"/companion-widget.css?v=3\">\n</head>";
    html.replacen("</head>", block, 1)
}

/// Adds the music follow-along card loader to a page that bypasses the main
/// injection pipeline. The script does nothing until music has been started.
pub fn inject_music_widget(html: &str) -> String {
    if html.contains("/music-widget.js") {
        return html.to_string();
    }
    html.replacen(
        "</head>",
        "<script src=\"/music-widget.js?v=8\" defer></script>\n</head>",
        1,
    )
}

/// `injectSharedHead(html)`.
pub fn inject_shared_head(html: &str) -> String {
    let mut html = html.to_string();
    if !html.contains("/popup.js") {
        let block = "<link rel=\"preconnect\" href=\"https://fonts.googleapis.com\">\n<link rel=\"preconnect\" href=\"https://fonts.gstatic.com\" crossorigin>\n<script src=\"/popup.js?v=3\"></script>\n<script src=\"/pwa-install.js\" defer></script>\n<link rel=\"manifest\" href=\"/manifest.json\">\n<meta name=\"theme-color\" content=\"#05070d\">\n<meta name=\"mobile-web-app-capable\" content=\"yes\">\n<meta name=\"apple-mobile-web-app-capable\" content=\"yes\">\n<meta name=\"apple-mobile-web-app-status-bar-style\" content=\"black-translucent\">\n<link rel=\"apple-touch-icon\" sizes=\"180x180\" href=\"/apple-touch-icon.png\">\n</head>";
        html = html.replacen("</head>", block, 1);
    }
    // Independent of the popup.js guard above: a page that already
    // hardcodes popup.js in its own markup (e.g. the homepage) would
    // otherwise short-circuit this whole block and silently drop the
    // companion widget on exactly those pages.
    if !html.contains("/companion-widget.js") {
        let block = "<script src=\"/companion-widget.js?v=5\" defer></script>\n<link rel=\"stylesheet\" href=\"/companion-widget.css?v=3\">\n</head>";
        html = html.replacen("</head>", block, 1);
    }
    html = inject_music_widget(&html);
    if html.contains("name=\"viewport\"") {
        if !html.contains("viewport-fit") {
            html = replace_first_viewport(&html, ", viewport-fit=cover");
        }
        if !html.contains("interactive-widget") {
            html = replace_first_viewport(&html, ", interactive-widget=resizes-content");
        }
    }
    html
}

/// JS regex: `/(<meta[^>]*name="viewport"[^>]*content=")([^"]*)("[^>]*>)/i`
/// with the captured content extended. Replaces the FIRST match.
pub fn replace_first_viewport(html: &str, addition: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    #[allow(clippy::expect_used)]
    let re = RE.get_or_init(|| {
        regex::Regex::new("(?i)(<meta[^>]*name=\"viewport\"[^>]*content=\")([^\"]*)(\"[^>]*>)")
            .expect("static regex")
    });
    re.replace(html, |caps: &regex::Captures| {
        format!("{}{}{}{}", &caps[1], &caps[2], addition, &caps[3])
    })
    .into_owned()
}

/// `recaptchaLoaderStr(recaptchaHost, rcKey)` — exact JS string.
pub fn recaptcha_loader_str(recaptcha_host: &str, rc_key: &str) -> String {
    format!(
        "<script>\n  window.getCaptchaToken = function(action) {{\n    return new Promise(function(resolve) {{\n      function load() {{\n        if (window._mitchRcLoading) return;\n        window._mitchRcLoading = true;\n        var s = document.createElement('script');\n        s.src = 'https://{recaptcha_host}/recaptcha/api.js?render={rc_key}';\n        s.async = true;\n        document.head.appendChild(s);\n      }}\n      let attempts = 0;\n      function checkAndExecute() {{\n        if (window.grecaptcha && window.grecaptcha.ready) {{\n          grecaptcha.ready(function() {{\n            grecaptcha.execute('{rc_key}', {{action: action || 'page_view'}}).then(function(token) {{\n              resolve(token);\n            }}).catch(function() {{\n              resolve(null);\n            }});\n          }});\n        }} else {{\n          load();\n          attempts++;\n          if (attempts < 100) {{\n            setTimeout(checkAndExecute, 100);\n          }} else {{\n            resolve(null);\n          }}\n        }}\n      }}\n      checkAndExecute();\n    }});\n  }};\n</script>\n"
    )
}

/// readability.css's rules (line-height, min tap targets, focus rings) are
/// now part of app.css's consolidated stylesheet, so this no longer injects
/// a separate <link> — kept as a passthrough rather than removed outright
/// since both call sites (the /team route, and every static HTML serve)
/// still call it unconditionally.
pub fn inject_readability(html: &str, _url_path: &str) -> String {
    html.to_string()
}

/// `injectBroadcast(html)`.
pub fn inject_broadcast(html: &str) -> String {
    if html.contains("/broadcast.js") {
        return html.to_string();
    }
    let tag = "<script src=\"/broadcast.js?v=11\" defer></script>";
    match html.rfind("</body>") {
        Some(i) => format!("{}{}{}", &html[..i], tag, &html[i..]),
        None => format!("{html}{tag}"),
    }
}

/// `stripBroadcast(html)` — regex from the JS, case-insensitive, global.
pub fn strip_broadcast(html: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    #[allow(clippy::expect_used)]
    let re = RE.get_or_init(|| {
        regex::Regex::new(
            r#"(?i)<script\b[^>]*\bsrc=["']/broadcast\.js(?:\?[^"']*)?["'][^>]*>\s*</script>"#,
        )
        .expect("static regex")
    });
    re.replace_all(html, "").into_owned()
}

/// True when a path is an embedded game runtime (broadcast/injections skip).
pub fn is_embedded_game_runtime(path: &str) -> bool {
    path.starts_with("/games/") && path != "/games/" && path != "/games/index.html"
}

/// Applies the site flags to a page: resolves `[[school]]…[[/school]]` markers
/// (kept, markers dropped, normally; dropped with their content when school
/// branding is hidden) and marks `<html>` with the flag classes (`no-vms`,
/// `no-bypass`, `no-school-branding`, see `flags.rs`) so `app.css` and
/// `app-shell.js` can hide what is switched off.
///
/// The markers work inside attributes and `<title>`, where CSS can't reach.
pub fn inject_flag_classes(html: &str, on_school_host: bool) -> String {
    let hide_school = crate::flags::no_school_branding() && !on_school_host;
    let mut html = strip_school_markers(html, hide_school);
    let classes = crate::flags::html_classes(on_school_host);
    if classes.is_empty() || html.contains("data-site-flags") {
        return html;
    }
    let tag = format!(
        "<script data-site-flags>document.documentElement.className+=' {classes}';</script>"
    );
    static HEAD: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    #[allow(clippy::expect_used)]
    let head = HEAD.get_or_init(|| regex::Regex::new(r"(?i)<head\b[^>]*>").expect("static regex"));
    html = match head.find(&html) {
        Some(found) => format!("{}{}{}", &html[..found.end()], tag, &html[found.end()..]),
        None => format!("{tag}{html}"),
    };
    html
}

/// `[[school]]text[[/school]]` is school-only copy: `hide` drops the whole span,
/// otherwise just the markers go.
fn strip_school_markers(html: &str, hide: bool) -> String {
    if !html.contains("[[school]]") {
        return html.to_string();
    }
    if !hide {
        return html.replace("[[school]]", "").replace("[[/school]]", "");
    }
    static SPAN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    #[allow(clippy::expect_used)]
    let span = SPAN.get_or_init(|| {
        regex::Regex::new(r"(?s)\[\[school\]\].*?\[\[/school\]\]").expect("static regex")
    });
    span.replace_all(html, "").into_owned()
}

pub fn inject_access_guard(html: &str) -> String {
    if html.contains("/ban-guard.js") {
        return html.to_string();
    }
    match html.rfind("</body>") {
        Some(index) => format!(
            "{}<script src=\"/ban-guard.js\" defer></script>{}",
            &html[..index],
            &html[index..]
        ),
        None => html.to_string(),
    }
}

/// Adds the fixed footer band (agreement, privacy, source links) that every
/// page on every host carries, rjuhsd.school included.
pub fn inject_credit(html: &str) -> String {
    let guarded = inject_access_guard(html);
    let html = guarded.as_str();
    if html.contains("id=\"site-credit\"") {
        return html.to_string();
    }
    let copy = r#"<span id="site-credit-copy"><span class="footer-agreement">By using mitch.pro you agree to the <a href="/use-agreement/" target="_blank">use agreement</a> and <a href="/privacy/" target="_blank">privacy policy</a>. </span><span class="footer-cookies">See also <a href="/cookies/" target="_blank">cookies</a> and <a href="/copyright/" target="_blank">copyright</a>. </span><span class="footer-oss"><span class="footer-oss-lead">mitch.pro is open source — </span><a href="https://github.com/mitch-pro/mitch.pro" target="_blank" rel="noopener">view the code yourself on GitHub</a></span><span class="footer-discord"> · <a href="https://discord.gg/nrBCnK7KM5" target="_blank" rel="noopener">Discord</a></span></span>"#;
    let band = format!(
        r#"<style>
:root {{ --site-credit-height: calc(29px + env(safe-area-inset-bottom, 0px)); }}
#site-credit-space {{ clear:both; height:var(--site-credit-height); flex:0 0 var(--site-credit-height); grid-column:1 / -1; pointer-events:none; }}
#site-credit {{ box-sizing:border-box; position:fixed; inset:auto 0 0; z-index:100000; width:100%; height:var(--site-credit-height); margin:0; padding:6px 16px calc(6px + env(safe-area-inset-bottom, 0px)); border-top:1px solid #8883; background:#88888818; backdrop-filter:blur(8px); -webkit-backdrop-filter:blur(8px); color:inherit; text-align:center; font:400 11px/16px system-ui,sans-serif; pointer-events:none; }}
#site-credit span {{ opacity:.7; }}
#site-credit a {{ pointer-events:auto; color:inherit; text-decoration:underline; }}
#site-credit a:hover {{ opacity:1; }}
#site-credit {{ display:grid; grid-template-columns:minmax(0,1fr) auto minmax(0,1fr); align-items:center; gap:8px; }}
#site-credit-copy {{ grid-column:2; white-space:nowrap; overflow:hidden; text-overflow:ellipsis; text-align:center; }}
#site-active {{ grid-column:3; justify-self:end; display:inline-flex; align-items:center; gap:5px; white-space:nowrap; font-variant-numeric:tabular-nums; }}
#site-active[hidden] {{ display:none; }}
#site-active::before {{ content:""; width:5px; height:5px; border-radius:50%; background:#78ad8b; flex:none; }}
@media (max-width:1100px) {{ #site-credit {{ grid-template-columns:minmax(0,1fr) auto; }} #site-credit-copy {{ grid-column:1; }} #site-active {{ grid-column:2; }} }}
@media (max-width:1020px) {{ .footer-discord {{ display:none !important; }} }}
@media (max-width:820px) {{ .footer-cookies {{ display:none !important; }} }}
@media (max-width:580px) {{ #site-credit-copy .footer-oss {{ display:none !important; }} #site-credit {{ font-size:10px; }} }}
@media (max-width:440px) {{ #site-active {{ display:none !important; }} }}
@media (max-width:380px) {{ #site-credit {{ padding-inline:10px; gap:5px; font-size:10px; }} }}
body #mobile-dock {{ bottom:calc(var(--site-credit-height) + 10px); }}
body .mobile-nav-dock {{ bottom:var(--site-credit-height); padding-bottom:6px; }}
@media (max-width:760px) {{ body.mitch-next #site-credit, body.mitch-next #site-credit-space {{ display:none !important; }} body.mitch-next #mobile-dock {{ bottom:max(10px, env(safe-area-inset-bottom, 0px)); }} }}
@media print {{ #site-credit {{ position:static; height:auto; padding:6px 16px; }} #site-credit-space {{ display:none; }} }}
</style><div id="site-credit-space" aria-hidden="true"></div><div id="site-credit">{copy}<span id="site-active" hidden title="Members online now"></span></div><script src="/site-status.js" defer></script>"#
    );
    match html.rfind("</body>") {
        Some(i) => format!("{}{}{}", &html[..i], band, &html[i..]),
        None => html.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presence_precedes_upstream_transports_and_preserves_legacy_page_context() {
        let html = "<HTML><HEAD lang=\"en\"><script>window.fetch=proxyFetch</script></HEAD></HTML>";
        let injected = inject_presence(html, Some("/games/chess/?name=\"a\"&mode=1"));
        assert!(injected.find("/presence.js").unwrap() < injected.find("window.fetch").unwrap());
        assert!(
            injected.contains("data-presence-page=\"/games/chess/?name=&quot;a&quot;&amp;mode=1\"")
        );
        assert_eq!(inject_presence(&injected, None), injected);
        assert!(inject_presence("<body>VM desktop</body>", None)
            .starts_with("<script src=\"/presence.js"));
    }

    #[test]
    fn credits_are_idempotent_and_the_same_on_every_host() {
        let html = "<html><body><main>Sign up</main></body></html>";
        let main = inject_credit(html);
        assert!(main.contains("By using mitch.pro you agree"));
        assert!(!main.contains("Made by Tyler and Mitch."));
        assert_eq!(main, inject_credit(&main));
        assert!(main.find("site-credit").unwrap() < main.find("</body>").unwrap());
    }

    #[test]
    fn school_markers_are_dropped_or_resolved() {
        let html = "a[[school]] for RJUHSD[[/school]] b[[school]]\nx\n[[/school]]c";
        assert_eq!(strip_school_markers(html, false), "a for RJUHSD b\nx\nc");
        assert_eq!(strip_school_markers(html, true), "a bc");
    }

    #[test]
    fn shared_head_injects_before_head_close_once() {
        let html = "<html><head><title>x</title></head><body></body></html>";
        let out = inject_shared_head(html);
        assert!(out.contains("<script src=\"/popup.js?v=3\"></script>"));
        assert!(!out.contains("</head>\n<meta"));
        assert!(out.matches("popup.js").count() == 1);
        // Idempotent: second call is a no-op.
        assert_eq!(out, inject_shared_head(&out));
    }

    #[test]
    fn viewport_additions_match_js_order() {
        let html = "<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">";
        let out = inject_shared_head(html);
        assert!(out.contains("width=device-width, initial-scale=1, viewport-fit=cover, interactive-widget=resizes-content"), "{out}");
        // The meta tag must stay intact (closing quote + > preserved).
        assert!(out.ends_with("\">"), "closing group preserved: {out}");
        assert!(
            out.matches('<').count() == 1,
            "no duplicated meta tag: {out}"
        );
    }

    #[test]
    fn broadcast_strip_matches_js() {
        let html = "a<script src=\"/broadcast.js?v=11\" defer></script>b<script SRC='/broadcast.js' ></script>c";
        assert_eq!(strip_broadcast(html), "abc");
    }

    #[test]
    fn readability_is_a_passthrough_now_that_its_merged_into_app_css() {
        let html = "<html><head></head></html>";
        assert_eq!(inject_readability(html, "/"), html);
        assert_eq!(inject_readability(html, "/games/chess/"), html);
    }
}

/// Line put in front of `/site-theme.js` when the server pins a holiday theme
/// (`MITCH_HOLIDAY_THEME` = `halloween`, `thanksgiving`, `christmas`, `newyear`, `valentines` or `none`). Anything
/// else, or nothing, pins nothing and the theme follows the date.
pub fn holiday_pin_prefix(value: Option<&str>) -> String {
    match value.map(str::trim) {
        Some(
            v @ ("halloween" | "thanksgiving" | "christmas" | "newyear" | "valentines" | "none"),
        ) => {
            format!("window.__holidayForce=\"{v}\";\n")
        }
        _ => String::new(),
    }
}

#[cfg(test)]
mod holiday_pin_tests {
    use super::holiday_pin_prefix;

    #[test]
    fn only_known_themes_are_pinned() {
        assert_eq!(
            holiday_pin_prefix(Some("christmas")),
            "window.__holidayForce=\"christmas\";\n"
        );
        assert_eq!(
            holiday_pin_prefix(Some(" thanksgiving ")),
            "window.__holidayForce=\"thanksgiving\";\n"
        );
        assert_eq!(
            holiday_pin_prefix(Some("none")),
            "window.__holidayForce=\"none\";\n"
        );
        // Nothing user-controlled can reach the script: unknown values are dropped.
        assert_eq!(holiday_pin_prefix(Some("x\";alert(1);//")), "");
        assert_eq!(holiday_pin_prefix(Some("")), "");
        assert_eq!(holiday_pin_prefix(None), "");
    }
}
