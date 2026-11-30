//! The legal pages (privacy, use agreement, cookies, copyright) and their
//! shared stylesheet open without signing in: the footer on every page links
//! to them, including the sign-in pages. A signed-in-only page still sends a
//! signed-out visitor to `/enroll/`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::TestServer;

#[tokio::test(flavor = "multi_thread")]
async fn legal_pages_open_without_signing_in() {
    let page = "<!doctype html><title>Legal</title>";
    let s = TestServer::start_with_webroot(
        &[
            ("privacy/index.html", page),
            ("use-agreement/index.html", page),
            ("cookies/index.html", page),
            ("copyright/index.html", page),
            ("profile/index.html", page),
            ("legal.css", "body{}"),
        ],
        &[],
        "/api/tester/status",
        403,
    )
    .await;
    for path in [
        "/privacy/",
        "/use-agreement/",
        "/cookies/",
        "/copyright/",
        "/cookies/index.html",
        "/legal.css",
    ] {
        let r = s.call(None, "GET", path, None).await;
        assert_eq!(r.status, 200, "{path}: {}", r.text);
    }
    let r = s.call(None, "GET", "/profile/", None).await;
    assert_eq!(r.status, 302, "signed-in pages still redirect");
}
