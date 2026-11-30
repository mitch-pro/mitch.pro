//! `/api/jellyfin/seerr/*`: requesting movies and shows through Seerr, as the
//! signed-in Jellyfin user. See `docs/jellyfin.md`, "Seerr".
//!
//! | endpoint | what |
//! | --- | --- |
//! | `GET seerr/discover?page=` | trending movies and shows |
//! | `GET seerr/search?q=&page=` | search |
//! | `GET seerr/media?type=movie\|tv&id=` | details, with per-season status for a show |
//! | `GET seerr/requests?page=` | the user's own requests, newest first |
//! | `POST seerr/request {type, id, seasons?}` | request a movie, or seasons of a show |
//! | `POST seerr/cancel {id}` | withdraw a pending request |
//! | `GET seerr/image/<size>/<file>` | a TMDB poster or backdrop |
//!
//! Reached through `routes/jellyfin.rs`, so the same access grant and Jellyfin
//! sign-in apply. Every call uses the account's Seerr session cookie; a
//! missing or expired session is renewed from the saved password the same
//! way Jellyfin sign-ins are (passphrase mode asks the user).

use super::jellyfin::{account_lock, api_client, err, qs, reauth_response, Reauth};
use crate::routes::me::json_response;
use crate::state::AppState;
use axum::http::{header, Method, StatusCode};
use axum::response::Response;
use mitch_lib::jellyfin::{self as jf, Link, SavedSignIn, StoreMode};
use mitch_lib::seerr::{self, Session};
use serde_json::{json, Value};
use std::time::Duration;

const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const REQUESTS_PAGE: i64 = 10;

fn seerr_failed() -> Response {
    err(
        502,
        "Seerr didn't answer. Try again in a moment.",
        "upstream",
    )
}

pub async fn handle(
    state: &AppState,
    lk: &Link,
    method: &Method,
    route: &str,
    body: &[u8],
    search: &str,
) -> Response {
    let Some(base) = seerr::base_url() else {
        return err(
            503,
            "Requests aren't set up on this server.",
            "seerr_not_configured",
        );
    };
    let get = *method == Method::GET || *method == Method::HEAD;
    let body_json = || serde_json::from_slice::<Value>(body).unwrap_or(Value::Null);
    match (get, route) {
        (true, "discover") => discover(state, lk, &base, search).await,
        (true, "search") => search_media(state, lk, &base, search).await,
        (true, "media") => media(state, lk, &base, search).await,
        (true, "requests") => requests(state, lk, &base, search).await,
        (false, "request") => request(state, lk, &base, &body_json()).await,
        (false, "cancel") => cancel(state, lk, &base, &body_json()).await,
        (true, r) if r.starts_with("image/") => image(&r[6..]).await,
        _ => err(404, "not found", "not_found"),
    }
}

// ── Sessions ────────────────────────────────────────────────────────────────

/// Signs in to Seerr with a Jellyfin username and password and stores the
/// session, replacing (and logging out) any earlier one. Called whenever the
/// server signs in to Jellyfin. Failures are logged, not returned.
pub async fn sign_in(state: &AppState, email: &str, username: &str, password: &str) {
    let Some(base) = seerr::base_url() else {
        return;
    };
    match login(&base, username, password).await {
        Ok((cookie, user_id)) => {
            if let Some(old) = seerr::get_session(&state.store, &state.keyring, email) {
                tokio::spawn(async move { logout(&old).await });
            }
            if seerr::save_session(&state.store, &state.keyring, email, &cookie, user_id).is_err() {
                tracing::warn!("[seerr] couldn't save a session");
            }
        }
        Err(code) => tracing::warn!("[seerr] sign-in for {} answered {code}", jf::log_id(email)),
    }
}

/// `POST /api/v1/auth/jellyfin`: the session cookie and Seerr user id, or the
/// HTTP status (0: no answer).
async fn login(base: &str, username: &str, password: &str) -> Result<(String, i64), u16> {
    let resp = api_client()
        .post(format!("{base}/api/v1/auth/jellyfin"))
        .json(&json!({ "username": username, "password": password }))
        .send()
        .await
        .map_err(|_| 0u16)?;
    let code = resp.status();
    if !code.is_success() {
        return Err(code.as_u16());
    }
    let cookie = seerr::session_cookie(
        resp.headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok()),
    )
    .ok_or(code.as_u16())?;
    let user_id = resp
        .json::<Value>()
        .await
        .ok()
        .and_then(|v| v.get("id").and_then(Value::as_i64))
        .ok_or(code.as_u16())?;
    Ok((cookie, user_id))
}

/// Ends a Seerr session upstream (best effort).
pub async fn logout(s: &Session) {
    let Some(base) = seerr::base_url() else {
        return;
    };
    let _ = api_client()
        .post(format!("{base}/api/v1/auth/logout"))
        .header(
            header::COOKIE,
            format!("{}={}", seerr::COOKIE_NAME, s.cookie),
        )
        .send()
        .await;
}

/// The account's Seerr session, made from the saved password if there is
/// none. `stale`: a session Seerr just refused, to replace.
async fn session(
    state: &AppState,
    lk: &Link,
    stale: Option<&Session>,
) -> Result<Session, Box<Response>> {
    let lock = account_lock(&lk.email);
    let _held = lock.lock().await;
    let current = seerr::get_session(&state.store, &state.keyring, &lk.email);
    match (current, stale) {
        (Some(c), Some(s)) if c.ctx_id != s.ctx_id => return Ok(c),
        (Some(c), None) => return Ok(c),
        (_, Some(s)) => seerr::delete_session(&state.store, &lk.email, Some(&s.ctx_id)),
        (None, None) => {}
    }
    let saved = jf::saved_sign_in(&state.store, &lk.email);
    let Some((user, pass)) = (match saved {
        Some(SavedSignIn {
            mode: StoreMode::Server,
            ..
        }) => jf::server_credentials(&state.store, &state.keyring, &lk.email),
        Some(SavedSignIn {
            mode: StoreMode::Passphrase,
            ..
        }) => return Err(Box::new(reauth_response(Reauth::PassphraseNeeded))),
        _ => None,
    }) else {
        return Err(Box::new(reauth_response(Reauth::SignInNeeded(
            "Sign in again to use requests.",
        ))));
    };
    let Some(base) = seerr::base_url() else {
        return Err(Box::new(seerr_failed()));
    };
    match login(&base, &user, &pass).await {
        Ok((cookie, uid)) => {
            seerr::save_session(&state.store, &state.keyring, &lk.email, &cookie, uid)
                .map_err(|_| Box::new(seerr_failed()))
        }
        Err(401 | 403) => Err(Box::new(err(
            403,
            "Seerr didn't accept your Jellyfin account. Ask the owner to allow it in Seerr.",
            "seerr_refused",
        ))),
        Err(_) => Err(Box::new(seerr_failed())),
    }
}

/// One JSON call to Seerr as the user. A 401 renews the session once. Seerr's
/// own refusals (no permission, quota reached) come back with its message.
async fn call(
    state: &AppState,
    lk: &Link,
    base: &str,
    method: Method,
    path: &str,
    body: Option<&Value>,
) -> Result<(Session, Value), Box<Response>> {
    let mut sess = session(state, lk, None).await?;
    for attempt in 0..2 {
        let mut req = api_client()
            .request(method.clone(), format!("{base}/api/v1{path}"))
            .header(
                header::COOKIE,
                format!("{}={}", seerr::COOKIE_NAME, sess.cookie),
            )
            .header(header::ACCEPT, "application/json");
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req.send().await.map_err(|e| {
            tracing::warn!("[seerr] request failed: {}", e.without_url());
            Box::new(seerr_failed())
        })?;
        let code = resp.status();
        if code == StatusCode::UNAUTHORIZED && attempt == 0 {
            sess = session(state, lk, Some(&sess)).await?;
            continue;
        }
        let bytes = resp.bytes().await.map_err(|_| Box::new(seerr_failed()))?;
        let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        if !code.is_success() {
            let msg = v
                .get("message")
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty() && m.len() < 300)
                .unwrap_or("Seerr refused that.");
            tracing::info!(
                "[seerr] {} answered {code}",
                path.split('?').next().unwrap_or("")
            );
            let status = if code.is_client_error() { 400 } else { 502 };
            return Err(Box::new(err(status, msg, "seerr_refused")));
        }
        return Ok((sess, v));
    }
    Err(Box::new(seerr_failed()))
}

fn page_of(search: &str) -> u32 {
    qs(search, "page").parse::<u32>().unwrap_or(1).clamp(1, 500)
}

// ── Browsing ────────────────────────────────────────────────────────────────

async fn discover(state: &AppState, lk: &Link, base: &str, search: &str) -> Response {
    let path = format!("/discover/trending?page={}", page_of(search));
    match call(state, lk, base, Method::GET, &path, None).await {
        Ok((_, v)) => json_response(200, seerr::slim_page(&v)),
        Err(r) => *r,
    }
}

async fn search_media(state: &AppState, lk: &Link, base: &str, search: &str) -> Response {
    let q = qs(search, "q");
    let q = q.trim();
    if q.is_empty() || q.chars().count() > 100 {
        return err(400, "Enter something to search for.", "invalid");
    }
    if !super::music::allow(&lk.email, "seerr-search", 40, Duration::from_secs(60)) {
        return err(429, "Slow down a little.", "rate_limited");
    }
    let path = format!(
        "/search?query={}&page={}",
        seerr::encode_query(q),
        page_of(search)
    );
    match call(state, lk, base, Method::GET, &path, None).await {
        Ok((_, v)) => json_response(200, seerr::slim_page(&v)),
        Err(r) => *r,
    }
}

/// `type` and TMDB `id` from a query string or body.
fn media_key(kind: &str, id: Option<i64>) -> Option<(&'static str, i64)> {
    let kind = match kind {
        "movie" => "movie",
        "tv" => "tv",
        _ => return None,
    };
    let id = id.filter(|n| (1..1_000_000_000).contains(n))?;
    Some((kind, id))
}

async fn media(state: &AppState, lk: &Link, base: &str, search: &str) -> Response {
    let Some((kind, id)) = media_key(&qs(search, "type"), qs(search, "id").parse().ok()) else {
        return err(400, "bad id", "invalid");
    };
    match call(state, lk, base, Method::GET, &format!("/{kind}/{id}"), None).await {
        Ok((_, v)) => json_response(200, seerr::slim_details(kind, &v)),
        Err(r) => *r,
    }
}

async fn requests(state: &AppState, lk: &Link, base: &str, search: &str) -> Response {
    let skip = (i64::from(page_of(search)) - 1) * REQUESTS_PAGE;
    // requestedBy is filled in once the session (and so the Seerr user id) is known.
    let sess = match session(state, lk, None).await {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let path = format!(
        "/request?take={REQUESTS_PAGE}&skip={skip}&filter=all&sort=added&requestedBy={}",
        sess.user_id
    );
    let v = match call(state, lk, base, Method::GET, &path, None).await {
        Ok((_, v)) => v,
        Err(r) => return *r,
    };
    let mut rows: Vec<Value> = v
        .get("results")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(seerr::slim_request).collect())
        .unwrap_or_default();
    // Seerr's list has no titles or posters: look each one up (in parallel).
    let lookups = rows.iter().map(|r| {
        let kind = r["type"].as_str().unwrap_or("movie").to_string();
        let id = r["tmdbId"].as_i64().unwrap_or(0);
        async move {
            if id <= 0 {
                return Value::Null;
            }
            call(state, lk, base, Method::GET, &format!("/{kind}/{id}"), None)
                .await
                .map(|(_, d)| seerr::slim_details(&kind, &d))
                .unwrap_or(Value::Null)
        }
    });
    let details = futures_util::future::join_all(lookups).await;
    for (row, d) in rows.iter_mut().zip(details) {
        for k in ["title", "year", "poster"] {
            row[k] = d.get(k).cloned().unwrap_or(Value::Null);
        }
    }
    let total = v
        .pointer("/pageInfo/results")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    json_response(
        200,
        json!({ "requests": rows, "total": total, "pageSize": REQUESTS_PAGE }),
    )
}

async fn request(state: &AppState, lk: &Link, base: &str, body: &Value) -> Response {
    let Some((kind, id)) = media_key(
        body.get("type").and_then(Value::as_str).unwrap_or(""),
        body.get("id").and_then(Value::as_i64),
    ) else {
        return err(400, "bad id", "invalid");
    };
    if !super::music::allow(&lk.email, "seerr-request", 30, Duration::from_secs(600)) {
        return err(
            429,
            "That's a lot of requests. Wait a few minutes.",
            "rate_limited",
        );
    }
    let mut req = json!({ "mediaType": kind, "mediaId": id, "is4k": false });
    if kind == "tv" {
        let seasons: Vec<i64> = body
            .get("seasons")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_i64)
                    .filter(|n| (1..=200).contains(n))
                    .collect()
            })
            .unwrap_or_default();
        if seasons.is_empty() || seasons.len() > 200 {
            return err(400, "Pick at least one season.", "invalid");
        }
        req["seasons"] = json!(seasons);
    }
    match call(state, lk, base, Method::POST, "/request", Some(&req)).await {
        Ok((_, v)) => json_response(200, json!({ "request": seerr::slim_request(&v) })),
        Err(r) => *r,
    }
}

async fn cancel(state: &AppState, lk: &Link, base: &str, body: &Value) -> Response {
    let Some(id) = body
        .get("id")
        .and_then(Value::as_i64)
        .filter(|n| (1..1_000_000_000).contains(n))
    else {
        return err(400, "bad id", "invalid");
    };
    match call(
        state,
        lk,
        base,
        Method::DELETE,
        &format!("/request/{id}"),
        None,
    )
    .await
    {
        Ok(_) => json_response(200, json!({ "ok": true })),
        Err(r) => *r,
    }
}

/// TMDB artwork, fetched by the server so the browser doesn't contact TMDB.
/// Only `image.tmdb.org/t/p/<size>/<file>` with an allowlisted size and a
/// plain file name.
async fn image(rest: &str) -> Response {
    let Some((size, file)) = rest.split_once('/') else {
        return err(404, "not found", "not_found");
    };
    if !seerr::valid_image_path(size, file) {
        return err(404, "not found", "not_found");
    }
    let Ok(resp) = api_client()
        .get(format!("https://image.tmdb.org/t/p/{size}/{file}"))
        .send()
        .await
    else {
        return seerr_failed();
    };
    if !resp.status().is_success()
        || resp
            .content_length()
            .is_some_and(|n| n > MAX_IMAGE_BYTES as u64)
    {
        return err(404, "no image", "not_found");
    }
    let mime = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .filter(|m| m.starts_with("image/") && !m.contains("svg"))
        .unwrap_or("image/jpeg")
        .to_string();
    let Ok(bytes) = resp.bytes().await else {
        return seerr_failed();
    };
    if bytes.len() > MAX_IMAGE_BYTES {
        return seerr_failed();
    }
    Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, "private, max-age=604800")
        .header("x-content-type-options", "nosniff")
        .body(axum::body::Body::from(bytes))
        .unwrap_or_default()
}
