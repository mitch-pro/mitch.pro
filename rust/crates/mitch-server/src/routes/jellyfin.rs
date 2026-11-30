//! `/api/jellyfin/*`: a Jellyfin client that runs on this server.
//! See `docs/jellyfin.md` for the whole design.
//!
//! The browser never talks to Jellyfin. It signs in by sending its Jellyfin
//! username and password encrypted to this process (see
//! `mitch_lib::jellyfin::TransportKey`); the server signs in to the Jellyfin
//! server named by `JELLYFIN_URL`, keeps only the access token (sealed at
//! rest), and from then on makes every Jellyfin call, including the video
//! stream, with that token. Watch history and resume points are Jellyfin's own
//! (the server reports playback to Jellyfin like any other client).
//!
//! | endpoint | what |
//! | --- | --- |
//! | `GET status` | whether Jellyfin is set up here, and this account's sign-in |
//! | `GET key` | the public key to encrypt a sign-in to |
//! | `POST link` | `{kid, epk, iv, ct}`: sign in to Jellyfin |
//! | `POST unlink` | sign out (the token is revoked at Jellyfin too) |
//! | `GET home` | continue watching, next up, recently added, libraries |
//! | `GET items?parent=&q=&start=&sort=` | a library or folder, or a search |
//! | `GET item?id=` | one item, plus its seasons for a series |
//! | `GET episodes?series=&season=` | a season's episodes |
//! | `GET history?start=` | watched movies and episodes, newest first |
//! | `GET image/<id>/<Primary\|Backdrop\|Thumb>?w=` | artwork |
//! | `POST play` | `{id, audio?}`: starts a playback session, returns the stream URL and tracks |
//! | `GET hls/<id>/<file>` | the HLS playlists and segments |
//! | `GET subs/<id>/<source>/<index>.vtt` | a text subtitle track as WebVTT |
//! | `POST progress` | `{event: start\|progress\|stop, ...}`: reports playback to Jellyfin |
//! | `POST played` | `{id, played}`: marks watched / unwatched |
//!
//! Every endpoint needs a site login and Jellyfin access granted by the owner
//! (`mitch_lib::jellyfin::has_access`; 404 without it, like the page).
//! Everything but `status`, `key` and `link` also needs a Jellyfin sign-in. If Jellyfin answers 401 (token
//! revoked, user deleted), the link is dropped and the page asks to sign in
//! again.

use crate::routes::me::{cookies_of, json_response, me_uid};
use crate::state::AppState;
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::Response;
use mitch_lib::jellyfin::{self as jf, HandoffError, Link};
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

const LIST_FIELDS: &str = "PrimaryImageAspectRatio";
const PAGE_SIZE: u32 = 60;
const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_PLAYLIST_BYTES: usize = 4 * 1024 * 1024;
const MAX_SUBTITLE_BYTES: usize = 4 * 1024 * 1024;

fn transport_key() -> &'static jf::TransportKey {
    static KEY: OnceLock<jf::TransportKey> = OnceLock::new();
    KEY.get_or_init(jf::TransportKey::generate)
}

/// API calls: short timeout, no redirects (a redirect could only point the
/// token somewhere else).
fn api_client() -> &'static reqwest::Client {
    static C: OnceLock<reqwest::Client> = OnceLock::new();
    C.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default()
    })
}

/// Media: a segment can wait on the transcoder for a while.
fn media_client() -> &'static reqwest::Client {
    static C: OnceLock<reqwest::Client> = OnceLock::new();
    C.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(180))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default()
    })
}

fn email_of(state: &AppState, headers: &HeaderMap) -> Option<String> {
    let cookies = cookies_of(state, headers);
    mitch_lib::auth::email_from_sid(&state.store, &state.id_secret, &me_uid(&cookies))
}

fn qs(search: &str, key: &str) -> String {
    url::form_urlencoded::parse(search.as_bytes())
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default()
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn err(code: u16, error: &str, kind: &str) -> Response {
    json_response(code, json!({ "error": error, "code": kind }))
}

fn not_linked() -> Response {
    err(403, "Sign in to Jellyfin first.", "not_linked")
}

fn upstream_failed() -> Response {
    err(
        502,
        "Jellyfin didn't answer. Try again in a moment.",
        "upstream",
    )
}

fn no_content() -> Response {
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(axum::body::Body::empty())
        .unwrap_or_default()
}

pub async fn handle(
    state: &Arc<AppState>,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    search: &str,
) -> Option<Response> {
    let route = path.strip_prefix("/api/jellyfin/")?;
    let get = method == Method::GET || method == Method::HEAD;
    let post = method == Method::POST;
    let known = match route {
        "status" | "key" | "home" | "items" | "item" | "episodes" | "history" => get,
        "link" | "unlink" | "play" | "progress" | "played" => post,
        r if r.starts_with("image/") || r.starts_with("hls/") || r.starts_with("subs/") => get,
        _ => false,
    };
    if !known {
        return None;
    }
    let Some(email) = email_of(state, headers) else {
        return Some(json_response(401, json!({ "error": "not logged in" })));
    };
    if !jf::has_access(&state.store, &email) {
        return Some(err(404, "not found", "no_access"));
    }
    let Some(base) = jf::base_url() else {
        return Some(err(
            503,
            "Jellyfin isn't set up on this server.",
            "not_configured",
        ));
    };
    match route {
        "status" => return Some(status(state, &email, &base)),
        "key" => {
            let k = transport_key();
            return Some(json_response(
                200,
                json!({ "kid": k.kid(), "publicKey": k.public_b64(), "now": now_ms() }),
            ));
        }
        "link" => return Some(link(state, &email, &base, body).await),
        _ => {}
    }
    let Some(lk) = current_link(state, &email, &base) else {
        return Some(not_linked());
    };
    let body_json = || serde_json::from_slice::<Value>(body).unwrap_or(Value::Null);
    Some(match route {
        "unlink" => unlink(state, &lk).await,
        "home" => home(state, &lk).await,
        "items" => items(state, &lk, search).await,
        "item" => item(state, &lk, search).await,
        "episodes" => episodes(state, &lk, search).await,
        "history" => history(state, &lk, search).await,
        "play" => play(state, &lk, &body_json()).await,
        "progress" => progress(state, &lk, &body_json()).await,
        "played" => played(state, &lk, &body_json()).await,
        r if r.starts_with("image/") => image(&lk, &r[6..], search).await,
        r if r.starts_with("hls/") => hls(state, &lk, &r[4..], search).await,
        r => subtitles(&lk, &r[5..]).await,
    })
}

/// Whether the signed-in visitor may open `/jellyfin/` (used by the page gate).
pub fn viewer_has_access(state: &AppState, headers: &HeaderMap) -> bool {
    email_of(state, headers).is_some_and(|e| jf::has_access(&state.store, &e))
}

/// Removes an account's access and its Jellyfin sign-in, revoking the token at
/// Jellyfin too (best effort, in the background).
pub fn revoke_access(state: &AppState, email: &str) {
    let norm = mitch_lib::auth::normalize_email(email);
    let links: Vec<Link> = [email, norm.as_str()]
        .iter()
        .filter_map(|e| jf::get_link(&state.store, &state.keyring, e))
        .collect();
    jf::revoke_access(&state.store, email);
    for lk in links {
        tokio::spawn(async move { logout_upstream(&lk).await });
    }
}

/// The account's link, if it was made against the server configured now.
/// A link to a different server (the URL changed) is dropped.
fn current_link(state: &AppState, email: &str, base: &str) -> Option<Link> {
    let lk = jf::get_link(&state.store, &state.keyring, email)?;
    if lk.server_url != base {
        jf::delete_link(&state.store, email, &lk.device_id);
        return None;
    }
    Some(lk)
}

fn status(state: &AppState, email: &str, base: &str) -> Response {
    let lk = current_link(state, email, base);
    json_response(
        200,
        json!({
            "configured": true,
            "server": jf::display_host(base),
            "linked": lk.is_some(),
            "username": lk.map(|l| l.username),
        }),
    )
}

// ── Upstream calls ──────────────────────────────────────────────────────────

enum Up {
    Ok(Value),
    SignedOut,
    Failed,
}

/// One JSON call to Jellyfin as the linked user. A 401 drops the link.
async fn call(state: &AppState, lk: &Link, method: Method, path: &str, body: Option<&Value>) -> Up {
    let url = format!("{}{path}", lk.server_url);
    let mut req = api_client()
        .request(method, &url)
        .header(
            header::AUTHORIZATION,
            jf::auth_header(&lk.device_id, Some(&lk.token)),
        )
        .header(header::ACCEPT, "application/json");
    if let Some(b) = body {
        req = req.json(b);
    }
    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("[jellyfin] request failed: {}", e.without_url());
            return Up::Failed;
        }
    };
    let status = resp.status();
    if status == StatusCode::UNAUTHORIZED {
        tracing::info!(
            "[jellyfin] token refused for {}; signing out",
            jf::log_id(&lk.email)
        );
        jf::delete_link(&state.store, &lk.email, &lk.device_id);
        // A newer sign-in replaced this one while the request was in flight:
        // the user isn't signed out, this request just used the old token.
        if jf::get_link(&state.store, &state.keyring, &lk.email).is_some() {
            return Up::Failed;
        }
        return Up::SignedOut;
    }
    if !status.is_success() {
        tracing::warn!(
            "[jellyfin] {} answered {status}",
            path.split('?').next().unwrap_or("")
        );
        return Up::Failed;
    }
    if status == StatusCode::NO_CONTENT {
        return Up::Ok(Value::Null);
    }
    match resp.bytes().await {
        Ok(b) if b.is_empty() => Up::Ok(Value::Null),
        Ok(b) => serde_json::from_slice(&b).map(Up::Ok).unwrap_or(Up::Failed),
        Err(_) => Up::Failed,
    }
}

async fn get_json(state: &AppState, lk: &Link, path: &str) -> Up {
    call(state, lk, Method::GET, path, None).await
}

/// Maps a failed call to the page's response.
fn up_err(u: Up) -> Response {
    match u {
        Up::SignedOut => err(
            403,
            "Your Jellyfin sign-in expired. Sign in again.",
            "not_linked",
        ),
        _ => upstream_failed(),
    }
}

// ── Sign in / out ───────────────────────────────────────────────────────────

async fn link(state: &AppState, email: &str, base: &str, body: &[u8]) -> Response {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return err(400, "bad request", "invalid");
    };
    let creds = match transport_key().open_credentials(&v, now_ms()) {
        Ok(c) => c,
        Err(HandoffError::WrongKey) => {
            return err(409, "The server's key changed. Try again.", "key_changed")
        }
        Err(HandoffError::Invalid) => {
            return err(
                400,
                "That sign-in couldn't be read. Reload and try again.",
                "invalid",
            )
        }
    };
    if !super::music::allow(email, "jellyfin-login", 8, Duration::from_secs(600)) {
        return err(
            429,
            "Too many sign-in attempts. Wait a few minutes.",
            "rate_limited",
        );
    }
    let device_id = jf::new_device_id();
    let resp = api_client()
        .post(format!("{base}/Users/AuthenticateByName"))
        .header(header::AUTHORIZATION, jf::auth_header(&device_id, None))
        .json(&json!({ "Username": creds.username, "Pw": creds.password }))
        .send()
        .await;
    drop(creds);
    let resp = match resp {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("[jellyfin] sign-in request failed: {}", e.without_url());
            return upstream_failed();
        }
    };
    let code = resp.status();
    if code == StatusCode::UNAUTHORIZED || code == StatusCode::FORBIDDEN {
        return err(403, "Wrong username or password.", "bad_credentials");
    }
    if !code.is_success() {
        tracing::warn!("[jellyfin] sign-in answered {code}");
        return upstream_failed();
    }
    let Ok(v) = resp.json::<Value>().await else {
        return upstream_failed();
    };
    let token = v.get("AccessToken").and_then(Value::as_str).unwrap_or("");
    let user_id = v.pointer("/User/Id").and_then(Value::as_str).unwrap_or("");
    let username = v
        .pointer("/User/Name")
        .and_then(Value::as_str)
        .unwrap_or("");
    if token.is_empty() || jf::normalize_item_id(user_id).is_none() {
        return upstream_failed();
    }
    // Replacing an older sign-in: revoke its token.
    if let Some(old) = jf::get_link(&state.store, &state.keyring, email) {
        tokio::spawn(async move { logout_upstream(&old).await });
    }
    let new = Link {
        email: email.to_string(),
        server_url: base.to_string(),
        user_id: user_id.to_string(),
        username: username.to_string(),
        device_id,
        token: token.to_string(),
    };
    if jf::save_link(&state.store, &state.keyring, &new).is_err() {
        return err(500, "Couldn't save the sign-in.", "storage");
    }
    json_response(
        200,
        json!({ "configured": true, "server": jf::display_host(base), "linked": true, "username": username }),
    )
}

async fn logout_upstream(lk: &Link) {
    let _ = api_client()
        .post(format!("{}/Sessions/Logout", lk.server_url))
        .header(
            header::AUTHORIZATION,
            jf::auth_header(&lk.device_id, Some(&lk.token)),
        )
        .send()
        .await;
}

async fn unlink(state: &AppState, lk: &Link) -> Response {
    logout_upstream(lk).await;
    jf::delete_link(&state.store, &lk.email, &lk.device_id);
    json_response(200, json!({ "ok": true }))
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ── Browsing ────────────────────────────────────────────────────────────────

async fn home(state: &AppState, lk: &Link) -> Response {
    let u = &lk.user_id;
    let resume = format!(
        "/UserItems/Resume?userId={u}&limit=16&mediaTypes=Video&fields={LIST_FIELDS}&enableImageTypes=Primary,Backdrop,Thumb"
    );
    let next_up = format!("/Shows/NextUp?userId={u}&limit=16&fields={LIST_FIELDS}");
    let latest = format!("/Items/Latest?userId={u}&limit=24&fields={LIST_FIELDS}");
    let views = format!("/UserViews?userId={u}");
    let (r, n, l, v) = tokio::join!(
        get_json(state, lk, &resume),
        get_json(state, lk, &next_up),
        get_json(state, lk, &latest),
        get_json(state, lk, &views),
    );
    let mut out = serde_json::Map::new();
    for (k, res) in [("resume", r), ("nextUp", n), ("latest", l), ("views", v)] {
        match res {
            Up::Ok(v) => {
                out.insert(k.into(), jf::slim_items(&v));
            }
            other => return up_err(other),
        }
    }
    out.insert("username".into(), Value::from(lk.username.clone()));
    json_response(200, Value::Object(out))
}

/// `start` query value, clamped.
fn start_of(search: &str) -> u32 {
    qs(search, "start").parse::<u32>().unwrap_or(0).min(100_000)
}

fn list_response(v: &Value, start: u32) -> Response {
    let total = v
        .get("TotalRecordCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    json_response(
        200,
        json!({ "items": jf::slim_items(v), "total": total, "start": start }),
    )
}

async fn items(state: &AppState, lk: &Link, search: &str) -> Response {
    let start = start_of(search);
    let q = qs(search, "q");
    let q = q.trim();
    if q.chars().count() > 100 {
        return err(400, "Search is too long.", "invalid");
    }
    let sort = match qs(search, "sort").as_str() {
        "added" => "DateCreated&sortOrder=Descending",
        "year" => "ProductionYear,SortName&sortOrder=Descending",
        "rating" => "CommunityRating&sortOrder=Descending",
        _ => "SortName&sortOrder=Ascending",
    };
    let mut path = format!(
        "/Items?userId={}&startIndex={start}&limit={PAGE_SIZE}&fields={LIST_FIELDS}&enableTotalRecordCount=true&sortBy={sort}",
        lk.user_id
    );
    let parent = qs(search, "parent");
    if !parent.is_empty() {
        let Some(p) = jf::normalize_item_id(&parent) else {
            return err(400, "bad id", "invalid");
        };
        path.push_str(&format!("&parentId={p}"));
    }
    if !q.is_empty() {
        path.push_str(&format!(
            "&searchTerm={}&recursive=true&includeItemTypes=Movie,Series,Episode,Video",
            enc(q)
        ));
    } else if parent.is_empty() {
        return err(400, "Pick a library.", "invalid");
    }
    match get_json(state, lk, &path).await {
        Up::Ok(v) => list_response(&v, start),
        other => up_err(other),
    }
}

async fn item(state: &AppState, lk: &Link, search: &str) -> Response {
    let Some(id) = jf::normalize_item_id(&qs(search, "id")) else {
        return err(400, "bad id", "invalid");
    };
    let v = match get_json(state, lk, &format!("/Items/{id}?userId={}", lk.user_id)).await {
        Up::Ok(v) => v,
        other => return up_err(other),
    };
    let mut out = json!({ "item": jf::slim_item(&v) });
    if v.get("Type").and_then(Value::as_str) == Some("Series") {
        let path = format!(
            "/Shows/{id}/Seasons?userId={}&fields={LIST_FIELDS}",
            lk.user_id
        );
        match get_json(state, lk, &path).await {
            Up::Ok(s) => out["seasons"] = jf::slim_items(&s),
            other => return up_err(other),
        }
    }
    json_response(200, out)
}

async fn episodes(state: &AppState, lk: &Link, search: &str) -> Response {
    let (Some(series), Some(season)) = (
        jf::normalize_item_id(&qs(search, "series")),
        jf::normalize_item_id(&qs(search, "season")),
    ) else {
        return err(400, "bad id", "invalid");
    };
    let path = format!(
        "/Shows/{series}/Episodes?userId={}&seasonId={season}&fields=Overview,{LIST_FIELDS}",
        lk.user_id
    );
    match get_json(state, lk, &path).await {
        Up::Ok(v) => json_response(200, json!({ "items": jf::slim_items(&v) })),
        other => up_err(other),
    }
}

async fn history(state: &AppState, lk: &Link, search: &str) -> Response {
    let start = start_of(search);
    let path = format!(
        "/Items?userId={}&recursive=true&includeItemTypes=Movie,Episode,Video&filters=IsPlayed&sortBy=DatePlayed&sortOrder=Descending&startIndex={start}&limit={PAGE_SIZE}&fields={LIST_FIELDS}&enableTotalRecordCount=true",
        lk.user_id
    );
    match get_json(state, lk, &path).await {
        Up::Ok(v) => list_response(&v, start),
        other => up_err(other),
    }
}

async fn image(lk: &Link, rest: &str, search: &str) -> Response {
    let Some((id, kind)) = rest.split_once('/') else {
        return err(400, "bad image", "invalid");
    };
    let Some(id) = jf::normalize_item_id(id) else {
        return err(400, "bad image", "invalid");
    };
    if !matches!(kind, "Primary" | "Backdrop" | "Thumb") {
        return err(400, "bad image", "invalid");
    }
    let w = qs(search, "w")
        .parse::<u32>()
        .unwrap_or(400)
        .clamp(80, 1920);
    let url = format!(
        "{}/Items/{id}/Images/{kind}?maxWidth={w}&quality=88",
        lk.server_url
    );
    let resp = api_client()
        .get(url)
        .header(
            header::AUTHORIZATION,
            jf::auth_header(&lk.device_id, Some(&lk.token)),
        )
        .send()
        .await;
    let Ok(resp) = resp else {
        return upstream_failed();
    };
    if resp.status() == StatusCode::NOT_FOUND {
        return err(404, "no image", "not_found");
    }
    if !resp.status().is_success()
        || resp
            .content_length()
            .is_some_and(|n| n > MAX_IMAGE_BYTES as u64)
    {
        return upstream_failed();
    }
    let mime = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .filter(|m| m.starts_with("image/") && !m.contains("svg"))
        .unwrap_or("image/jpeg")
        .to_string();
    let Ok(bytes) = resp.bytes().await else {
        return upstream_failed();
    };
    if bytes.len() > MAX_IMAGE_BYTES {
        return upstream_failed();
    }
    Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, "private, max-age=86400")
        .header("x-content-type-options", "nosniff")
        .body(axum::body::Body::from(bytes))
        .unwrap_or_default()
}

// ── Playback ────────────────────────────────────────────────────────────────

/// What this client can play: H.264/AAC in HLS. Direct play and direct
/// stream are off so Jellyfin always hands back an HLS URL; it still copies
/// streams that already fit (a remux, not a re-encode).
fn device_profile() -> Value {
    json!({
        "MaxStreamingBitrate": 40_000_000,
        "MaxStaticBitrate": 40_000_000,
        "DirectPlayProfiles": [],
        "TranscodingProfiles": [{
            "Container": "ts", "Type": "Video", "VideoCodec": "h264", "AudioCodec": "aac,mp3",
            "Protocol": "hls", "Context": "Streaming", "BreakOnNonKeyFrames": true,
            "MaxAudioChannels": "2", "MinSegments": 1
        }],
        "SubtitleProfiles": [
            { "Format": "vtt", "Method": "External" },
            { "Format": "srt", "Method": "External" },
            { "Format": "ass", "Method": "External" },
            { "Format": "ssa", "Method": "External" }
        ],
        "CodecProfiles": [],
        "ContainerProfiles": []
    })
}

fn valid_session_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

async fn play(state: &AppState, lk: &Link, body: &Value) -> Response {
    let Some(id) = body
        .get("id")
        .and_then(Value::as_str)
        .and_then(jf::normalize_item_id)
    else {
        return err(400, "bad id", "invalid");
    };
    if !super::music::allow(&lk.email, "jellyfin-play", 30, Duration::from_secs(60)) {
        return err(429, "Slow down a little.", "rate_limited");
    }
    let audio = body
        .get("audio")
        .and_then(Value::as_i64)
        .filter(|n| (0..1000).contains(n));
    let item = match get_json(state, lk, &format!("/Items/{id}?userId={}", lk.user_id)).await {
        Up::Ok(v) => v,
        other => return up_err(other),
    };
    let mut req = json!({
        "UserId": lk.user_id,
        "DeviceProfile": device_profile(),
        "EnableDirectPlay": false,
        "EnableDirectStream": false,
        "EnableTranscoding": true,
        "AllowVideoStreamCopy": true,
        "AllowAudioStreamCopy": true,
        "AutoOpenLiveStream": true
    });
    if let Some(a) = audio {
        req["AudioStreamIndex"] = Value::from(a);
    }
    let path = format!("/Items/{id}/PlaybackInfo?userId={}", lk.user_id);
    let info = match call(state, lk, Method::POST, &path, Some(&req)).await {
        Up::Ok(v) => v,
        other => return up_err(other),
    };
    let Some(source) = info
        .get("MediaSources")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    else {
        return err(422, "This item has nothing to play.", "no_media");
    };
    let Some(turl) = source.get("TranscodingUrl").and_then(Value::as_str) else {
        return err(422, "Jellyfin can't stream this item.", "no_media");
    };
    let source_id = source
        .get("Id")
        .and_then(Value::as_str)
        .and_then(jf::normalize_item_id);
    let session = info
        .get("PlaySessionId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let (Some(source_id), true) = (source_id, valid_session_id(session)) else {
        return upstream_failed();
    };
    let query = turl.split_once('?').map(|(_, q)| q).unwrap_or("");
    let query = jf::sanitize_hls_query(query, &lk.device_id);
    let mut audio_tracks = Vec::new();
    let mut subs = Vec::new();
    let streams = source
        .get("MediaStreams")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let default_audio = source
        .get("DefaultAudioStreamIndex")
        .and_then(Value::as_i64);
    for s in &streams {
        let idx = s.get("Index").and_then(Value::as_i64).unwrap_or(-1);
        let label = s
            .get("DisplayTitle")
            .or_else(|| s.get("Language"))
            .and_then(Value::as_str)
            .unwrap_or("Track")
            .to_string();
        let lang = s.get("Language").and_then(Value::as_str).unwrap_or("");
        match s.get("Type").and_then(Value::as_str) {
            Some("Audio") => audio_tracks.push(json!({
                "index": idx, "label": label,
                "selected": audio.or(default_audio) == Some(idx),
            })),
            Some("Subtitle")
                if s.get("IsTextSubtitleStream").and_then(Value::as_bool) == Some(true) =>
            {
                subs.push(json!({
                    "index": idx, "label": label, "lang": lang,
                    "default": s.get("IsDefault").and_then(Value::as_bool).unwrap_or(false),
                    "url": format!("/api/jellyfin/subs/{id}/{source_id}/{idx}.vtt"),
                }));
            }
            _ => {}
        }
    }
    json_response(
        200,
        json!({
            "item": jf::slim_item(&item),
            "mediaSourceId": source_id,
            "playSessionId": session,
            "url": format!("/api/jellyfin/hls/{id}/master.m3u8?{query}"),
            "audio": audio_tracks,
            "subtitles": subs,
        }),
    )
}

async fn hls(state: &AppState, lk: &Link, rest: &str, search: &str) -> Response {
    let Some((id, file)) = rest.split_once('/') else {
        return err(404, "not found", "not_found");
    };
    let (Some(id), true) = (jf::normalize_item_id(id), jf::hls_path_ok(file)) else {
        return err(404, "not found", "not_found");
    };
    let url = format!(
        "{}/videos/{id}/{file}?{}",
        lk.server_url,
        jf::sanitize_hls_query(search, &lk.device_id)
    );
    let resp = media_client()
        .get(url)
        .header(
            header::AUTHORIZATION,
            jf::auth_header(&lk.device_id, Some(&lk.token)),
        )
        .send()
        .await;
    let resp = match resp {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("[jellyfin] stream request failed: {}", e.without_url());
            return upstream_failed();
        }
    };
    if resp.status() == StatusCode::UNAUTHORIZED {
        jf::delete_link(&state.store, &lk.email, &lk.device_id);
        return not_linked();
    }
    if !resp.status().is_success() {
        tracing::warn!("[jellyfin] stream answered {}", resp.status());
        return upstream_failed();
    }
    if file.ends_with(".m3u8") {
        if resp
            .content_length()
            .is_some_and(|n| n > MAX_PLAYLIST_BYTES as u64)
        {
            return upstream_failed();
        }
        let Ok(text) = resp.text().await else {
            return upstream_failed();
        };
        if text.len() > MAX_PLAYLIST_BYTES {
            return upstream_failed();
        }
        return Response::builder()
            .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
            .header(header::CACHE_CONTROL, "no-store")
            .body(axum::body::Body::from(jf::sanitize_playlist(&text)))
            .unwrap_or_default();
    }
    let mime = if file.ends_with(".ts") {
        "video/mp2t"
    } else {
        "video/mp4"
    };
    let mut out = Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, "private, max-age=600")
        .header("x-content-type-options", "nosniff");
    if let Some(cl) = resp.headers().get(header::CONTENT_LENGTH) {
        out = out.header(header::CONTENT_LENGTH, cl);
    }
    out.body(axum::body::Body::from_stream(resp.bytes_stream()))
        .unwrap_or_default()
}

async fn subtitles(lk: &Link, rest: &str) -> Response {
    let parts: Vec<&str> = rest.split('/').collect();
    let [id, source, file] = parts.as_slice() else {
        return err(404, "not found", "not_found");
    };
    let index = file
        .strip_suffix(".vtt")
        .and_then(|n| n.parse::<u32>().ok())
        .filter(|n| *n < 1000);
    let (Some(id), Some(source), Some(index)) = (
        jf::normalize_item_id(id),
        jf::normalize_item_id(source),
        index,
    ) else {
        return err(404, "not found", "not_found");
    };
    let url = format!(
        "{}/Videos/{id}/{source}/Subtitles/{index}/0/Stream.vtt",
        lk.server_url
    );
    let resp = api_client()
        .get(url)
        .header(
            header::AUTHORIZATION,
            jf::auth_header(&lk.device_id, Some(&lk.token)),
        )
        .send()
        .await;
    let Ok(resp) = resp else {
        return upstream_failed();
    };
    if !resp.status().is_success()
        || resp
            .content_length()
            .is_some_and(|n| n > MAX_SUBTITLE_BYTES as u64)
    {
        return upstream_failed();
    }
    let Ok(text) = resp.text().await else {
        return upstream_failed();
    };
    if text.len() > MAX_SUBTITLE_BYTES {
        return upstream_failed();
    }
    Response::builder()
        .header(header::CONTENT_TYPE, "text/vtt; charset=utf-8")
        .header(header::CACHE_CONTROL, "private, max-age=3600")
        .header("x-content-type-options", "nosniff")
        .body(axum::body::Body::from(jf::clean_vtt(&text)))
        .unwrap_or_default()
}

/// Playback reports, so Jellyfin keeps the resume point and watch history.
async fn progress(state: &AppState, lk: &Link, body: &Value) -> Response {
    let s = |k: &str| body.get(k).and_then(Value::as_str).unwrap_or("");
    let (Some(item), Some(source)) = (
        jf::normalize_item_id(s("itemId")),
        jf::normalize_item_id(s("mediaSourceId")),
    ) else {
        return err(400, "bad id", "invalid");
    };
    let session = s("playSessionId");
    if !valid_session_id(session) {
        return err(400, "bad session", "invalid");
    }
    if !super::music::allow(&lk.email, "jellyfin-progress", 120, Duration::from_secs(60)) {
        return err(429, "Slow down a little.", "rate_limited");
    }
    let ticks = body
        .get("positionTicks")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let report = json!({
        "ItemId": item,
        "MediaSourceId": source,
        "PlaySessionId": session,
        "PositionTicks": ticks,
        "IsPaused": body.get("isPaused").and_then(Value::as_bool).unwrap_or(false),
        "CanSeek": true,
        "PlayMethod": "Transcode",
    });
    let endpoint = match s("event") {
        "start" => "/Sessions/Playing",
        "progress" => "/Sessions/Playing/Progress",
        "stop" => "/Sessions/Playing/Stopped",
        _ => return err(400, "bad event", "invalid"),
    };
    let res = call(state, lk, Method::POST, endpoint, Some(&report)).await;
    if s("event") == "stop" {
        // Free the transcoder right away instead of waiting for it to time out.
        let path = format!(
            "/Videos/ActiveEncodings?deviceId={}&playSessionId={session}",
            enc(&lk.device_id)
        );
        let _ = call(state, lk, Method::DELETE, &path, None).await;
    }
    match res {
        Up::Ok(_) => no_content(),
        other => up_err(other),
    }
}

async fn played(state: &AppState, lk: &Link, body: &Value) -> Response {
    let Some(id) = body
        .get("id")
        .and_then(Value::as_str)
        .and_then(jf::normalize_item_id)
    else {
        return err(400, "bad id", "invalid");
    };
    let mark = body.get("played").and_then(Value::as_bool).unwrap_or(true);
    let method = if mark { Method::POST } else { Method::DELETE };
    let path = format!("/UserPlayedItems/{id}?userId={}", lk.user_id);
    match call(state, lk, method, &path, None).await {
        Up::Ok(v) => json_response(
            200,
            json!({ "played": v.get("Played").and_then(Value::as_bool).unwrap_or(mark) }),
        ),
        other => up_err(other),
    }
}
