//! Jellyfin access is owner-granted (docs/jellyfin.md), against a real local
//! server: without a grant the page and API answer 404; only the owner can
//! grant or revoke; revoking removes the account's Jellyfin sign-in.
//! `JELLYFIN_URL` points at a closed port: nothing here contacts Jellyfin.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Reply, TestServer};
use serde_json::json;

const OWNER: &str = "owner@example.com";
const ADMIN: &str = "admin@example.com";
const MEMBER: &str = "member@example.com";
const PASS: &str = "FixtureControlsPassphrase37";
const ACCESS: &str = "/api/admin/jellyfin-access";

async fn staff_post(s: &TestServer, sid: &str, path: &str, body: serde_json::Value) -> Reply {
    s.call_with(
        Some(sid),
        "POST",
        path,
        Some(body),
        &[("X-Admin-Passphrase", PASS), ("Origin", &s.url)],
    )
    .await
}

async fn page_status(s: &TestServer, sid: &str) -> u16 {
    s.call(Some(sid), "GET", "/jellyfin/", None).await.status
}

#[tokio::test(flavor = "multi_thread")]
async fn jellyfin_needs_an_owner_grant() {
    let admins = json!({"owners": [OWNER], "admins": [ADMIN]}).to_string();
    let s = TestServer::start_with_env(
        &[(
            "jellyfin/index.html",
            "<!doctype html><title>Jellyfin</title>",
        )],
        &[("admins.json", &admins)],
        &[("JELLYFIN_URL", "http://127.0.0.1:9")],
        "/api/tester/status",
        403,
    )
    .await;
    let owner = s.session_for(OWNER);
    let admin = s.session_for(ADMIN);
    let member = s.session_for(MEMBER);
    for sid in [&owner, &admin] {
        let r = staff_post(
            &s,
            sid,
            "/api/admin/passphrase-status",
            json!({"passphrase": PASS}),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.text);
    }

    // No grant: the page and the API don't exist for the member.
    let st = s
        .call(Some(&member), "GET", "/api/jellyfin/status", None)
        .await;
    assert_eq!(st.status, 404, "{}", st.text);
    assert_eq!(st.json["code"], "no_access");
    assert_eq!(
        s.call(Some(&member), "GET", "/api/jellyfin/key", None)
            .await
            .status,
        404
    );
    for (method, path) in [
        ("GET", "/api/jellyfin/seerr/discover"),
        ("POST", "/api/jellyfin/unlock"),
        ("POST", "/api/jellyfin/forget"),
        ("POST", "/api/jellyfin/unlink"),
    ] {
        let r = s.call(Some(&member), method, path, Some(json!({}))).await;
        assert_eq!(r.status, 404, "{method} {path}: {}", r.text);
    }
    assert_eq!(page_status(&s, &member).await, 404);
    // A rotating alias URL resolves to /jellyfin/ before the gate runs.
    let alias = s.call(Some(&member), "GET", "/api/alias", None).await;
    let root = alias.json["root"].as_str().expect("alias root");
    let token = alias.json["sections"]["jellyfin"]
        .as_str()
        .expect("jellyfin alias");
    let path = format!("/{root}/{token}/");
    assert_eq!(s.call(Some(&member), "GET", &path, None).await.status, 404);
    assert_eq!(s.call(Some(&owner), "GET", &path, None).await.status, 200);

    // Owners have access without a grant.
    let st = s
        .call(Some(&owner), "GET", "/api/jellyfin/status", None)
        .await;
    assert_eq!(st.status, 200, "{}", st.text);
    assert_eq!(st.json["linked"], false);
    assert_eq!(page_status(&s, &owner).await, 200);

    // Only the owner manages the list, even admins can't.
    for sid in [&admin, &member] {
        let r = staff_post(&s, sid, ACCESS, json!({"email": MEMBER, "active": true})).await;
        assert_eq!(r.status, 403, "{}", r.text);
        assert!([401, 403].contains(&s.call(Some(sid), "GET", ACCESS, None).await.status));
    }
    assert_eq!(page_status(&s, &member).await, 404);

    // Grant.
    let r = staff_post(&s, &owner, ACCESS, json!({"email": MEMBER, "active": true})).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.json["accounts"][0]["email"], MEMBER);
    assert_eq!(r.json["accounts"][0]["grantedBy"], OWNER);
    let st = s
        .call(Some(&member), "GET", "/api/jellyfin/status", None)
        .await;
    assert_eq!(st.status, 200, "{}", st.text);
    assert_eq!(page_status(&s, &member).await, 200);

    // The member signs in to Jellyfin (row seeded directly), then is revoked:
    // access and the stored sign-in both go.
    s.db()
        .execute(
            "INSERT INTO jellyfin_accounts (email, server_url, jellyfin_user_id, jellyfin_username,
               device_id, token_sealed, created_at)
             VALUES (?1, 'http://127.0.0.1:9', 'u', 'm', 'dev1', x'00', 0)",
            [MEMBER],
        )
        .unwrap();
    let r = staff_post(
        &s,
        &owner,
        ACCESS,
        json!({"email": MEMBER, "active": false}),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.json["accounts"], json!([]));
    assert_eq!(page_status(&s, &member).await, 404);
    let rows: i64 = s
        .db()
        .query_row(
            "SELECT COUNT(*) FROM jellyfin_accounts WHERE email = ?1",
            [MEMBER],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0, "revoking access removes the Jellyfin sign-in");

    // The grant and revoke are in the admin log.
    let logged: i64 = s
        .db()
        .query_row(
            "SELECT COUNT(*) FROM admin_actions WHERE action IN ('grant_jellyfin_access', 'revoke_jellyfin_access')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(-1);
    assert_eq!(logged, 2);
}
