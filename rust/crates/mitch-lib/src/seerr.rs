//! Seerr (Jellyseerr/Overseerr) sessions for the Jellyfin page's Requests
//! tab, and the pure helpers its routes use. See `docs/jellyfin.md`, "Seerr".
//!
//! The server signs in to Seerr with the user's Jellyfin username and password
//! (`POST /api/v1/auth/jellyfin`), at the same moments it signs in to
//! Jellyfin. Seerr answers with an Express session cookie (`connect.sid`,
//! 30 days). That cookie value is the only thing kept, sealed with the master
//! key in `seerr_sessions` (purpose [`SESSION_PURPOSE`], context = a random id
//! in the row). Like Jellyfin, the browser never talks to Seerr or TMDB.

use crate::data::DataStore;
use crate::keyring::KeyRing;
use serde_json::{json, Map, Value};

/// Environment variable naming the Seerr server.
pub const URL_ENV: &str = "SEERR_URL";
/// `KeyRing` purpose for sealed Seerr session cookies.
pub const SESSION_PURPOSE: &str = "seerr-session-v1";
/// Seerr's session cookie.
pub const COOKIE_NAME: &str = "connect.sid";

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// The configured Seerr server, from [`URL_ENV`]; same rules as `JELLYFIN_URL`.
pub fn base_url() -> Option<String> {
    crate::jellyfin::normalize_base_url(&std::env::var(URL_ENV).unwrap_or_default())
}

/// An account's Seerr session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub email: String,
    pub ctx_id: String,
    pub cookie: String,
    pub user_id: i64,
}

pub fn get_session(store: &DataStore, keyring: &KeyRing, email: &str) -> Option<Session> {
    let (ctx_id, sealed, user_id): (String, Vec<u8>, i64) = store
        .conn()
        .query_row(
            "SELECT ctx_id, session_sealed, seerr_user_id FROM seerr_sessions WHERE email = ?1",
            rusqlite::params![email],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok()?;
    let cookie = keyring.open(SESSION_PURPOSE, &ctx_id, &sealed).ok()?;
    Some(Session {
        email: email.to_string(),
        ctx_id,
        cookie: String::from_utf8(cookie).ok()?,
        user_id,
    })
}

/// Stores (or replaces) the account's session; returns it.
pub fn save_session(
    store: &DataStore,
    keyring: &KeyRing,
    email: &str,
    cookie: &str,
    user_id: i64,
) -> rusqlite::Result<Session> {
    let ctx_id = crate::crypto::random_bytes_hex(16);
    let sealed = keyring.seal(SESSION_PURPOSE, &ctx_id, cookie.as_bytes());
    store.conn().execute(
        "INSERT INTO seerr_sessions (email, ctx_id, session_sealed, seerr_user_id, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(email) DO UPDATE SET ctx_id = ?2, session_sealed = ?3, seerr_user_id = ?4,
           created_at = ?5",
        rusqlite::params![email, ctx_id, sealed, user_id, now_millis()],
    )?;
    Ok(Session {
        email: email.to_string(),
        ctx_id,
        cookie: cookie.to_string(),
        user_id,
    })
}

/// Deletes the session, only if it is still the one with `ctx_id` (`None`:
/// whatever is there). A stale request must not delete a newer session.
pub fn delete_session(store: &DataStore, email: &str, ctx_id: Option<&str>) {
    let conn = store.conn();
    let _ = match ctx_id {
        Some(c) => conn.execute(
            "DELETE FROM seerr_sessions WHERE email = ?1 AND ctx_id = ?2",
            rusqlite::params![email, c],
        ),
        None => conn.execute(
            "DELETE FROM seerr_sessions WHERE email = ?1",
            rusqlite::params![email],
        ),
    };
}

/// The `connect.sid` value from a response's `Set-Cookie` headers.
pub fn session_cookie<'a>(set_cookies: impl IntoIterator<Item = &'a str>) -> Option<String> {
    set_cookies.into_iter().find_map(|h| {
        let first = h.split(';').next()?.trim();
        let (name, value) = first.split_once('=')?;
        (name.trim() == COOKIE_NAME && !value.is_empty() && value.len() <= 1024)
            .then(|| value.to_string())
    })
}

/// Percent-encodes a search term the way Seerr wants it: `%20` for spaces
/// (it rejects `+`), and every reserved character encoded.
pub fn encode_query(q: &str) -> String {
    let mut out = String::with_capacity(q.len() * 3);
    for b in q.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A TMDB poster/backdrop path from Seerr (`/abc123.jpg`), checked so the
/// image proxy can only fetch TMDB image files.
pub fn valid_image_path(size: &str, file: &str) -> bool {
    let size_ok = matches!(
        size,
        "w92" | "w154" | "w185" | "w300" | "w342" | "w500" | "w780" | "w1280"
    );
    let file_ok = file.rsplit_once('.').is_some_and(|(stem, ext)| {
        (1..=64).contains(&stem.len())
            && stem.bytes().all(|b| b.is_ascii_alphanumeric())
            && matches!(ext, "jpg" | "png" | "webp")
    });
    size_ok && file_ok
}

/// Turns `/abc.jpg` into the image file name, if it is a valid TMDB path.
fn image_file(v: Option<&Value>) -> Value {
    v.and_then(Value::as_str)
        .and_then(|p| p.strip_prefix('/'))
        .filter(|f| valid_image_path("w300", f))
        .map(Value::from)
        .unwrap_or(Value::Null)
}

fn year_of(v: &Value) -> Value {
    v.get("releaseDate")
        .or_else(|| v.get("firstAirDate"))
        .and_then(Value::as_str)
        .and_then(|d| d.get(..4))
        .and_then(|y| y.parse::<i64>().ok())
        .map(Value::from)
        .unwrap_or(Value::Null)
}

/// Media status from `mediaInfo` (1 unknown, 2 pending, 3 processing,
/// 4 partially available, 5 available, 6 blocklisted/deleted), and the
/// Jellyfin item id when it's in the library.
fn media_info(v: &Value, o: &mut Map<String, Value>) {
    let mi = v.get("mediaInfo");
    o.insert(
        "status".into(),
        Value::from(
            mi.and_then(|m| m.get("status"))
                .and_then(Value::as_i64)
                .unwrap_or(1),
        ),
    );
    let jf = mi
        .and_then(|m| m.get("jellyfinMediaId"))
        .and_then(Value::as_str)
        .and_then(crate::jellyfin::normalize_item_id);
    o.insert(
        "jellyfinId".into(),
        jf.map(Value::from).unwrap_or(Value::Null),
    );
}

/// A search or discover result (movies and shows only; people are dropped).
pub fn slim_result(v: &Value) -> Option<Value> {
    let kind = v.get("mediaType").and_then(Value::as_str)?;
    if kind != "movie" && kind != "tv" {
        return None;
    }
    let mut o = Map::new();
    o.insert("id".into(), Value::from(v.get("id")?.as_i64()?));
    o.insert("type".into(), Value::from(kind));
    let title = v
        .get("title")
        .or_else(|| v.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    o.insert("title".into(), Value::from(title));
    o.insert("year".into(), year_of(v));
    o.insert("poster".into(), image_file(v.get("posterPath")));
    o.insert(
        "overview".into(),
        Value::from(v.get("overview").and_then(Value::as_str).unwrap_or("")),
    );
    media_info(v, &mut o);
    Some(Value::Object(o))
}

/// `{page, totalPages, results}` with results slimmed.
pub fn slim_page(v: &Value) -> Value {
    let results: Vec<Value> = v
        .get("results")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(slim_result).collect())
        .unwrap_or_default();
    json!({
        "page": v.get("page").and_then(Value::as_i64).unwrap_or(1),
        "totalPages": v.get("totalPages").and_then(Value::as_i64).unwrap_or(1),
        "results": results,
    })
}

/// A movie or show's details, with seasons (number, name, episode count,
/// status) for a show. Season status comes from `mediaInfo.seasons`, and a
/// season someone already requested (pending or approved) is marked.
pub fn slim_details(kind: &str, v: &Value) -> Value {
    let mut base = v.clone();
    if let Some(o) = base.as_object_mut() {
        o.insert("mediaType".into(), Value::from(kind));
    }
    let mut out = slim_result(&base).unwrap_or_else(|| json!({}));
    if let Some(o) = out.as_object_mut() {
        o.insert("backdrop".into(), image_file(v.get("backdropPath")));
        let genres: Vec<Value> = v
            .get("genres")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|g| g.get("name").cloned())
                    .take(4)
                    .collect()
            })
            .unwrap_or_default();
        o.insert("genres".into(), Value::Array(genres));
        if let Some(rt) = v.get("runtime").and_then(Value::as_i64) {
            o.insert("runtime".into(), Value::from(rt));
        }
    }
    if kind == "tv" {
        let mut status_of = std::collections::HashMap::new();
        if let Some(ss) = v.pointer("/mediaInfo/seasons").and_then(Value::as_array) {
            for s in ss {
                if let (Some(n), Some(st)) = (
                    s.get("seasonNumber").and_then(Value::as_i64),
                    s.get("status").and_then(Value::as_i64),
                ) {
                    status_of.insert(n, st);
                }
            }
        }
        let mut requested = std::collections::HashSet::new();
        if let Some(reqs) = v.pointer("/mediaInfo/requests").and_then(Value::as_array) {
            for r in reqs {
                // Declined (3) and failed (4) requests can be made again.
                if matches!(r.get("status").and_then(Value::as_i64), Some(3 | 4)) {
                    continue;
                }
                for s in r
                    .get("seasons")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if let Some(n) = s.get("seasonNumber").and_then(Value::as_i64) {
                        requested.insert(n);
                    }
                }
            }
        }
        let seasons: Vec<Value> = v
            .get("seasons")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|s| {
                        let n = s.get("seasonNumber").and_then(Value::as_i64)?;
                        // Season 0 is specials; Seerr hides it unless enabled.
                        (n > 0).then(|| {
                            json!({
                                "number": n,
                                "name": s.get("name").and_then(Value::as_str).unwrap_or(""),
                                "episodes": s.get("episodeCount").and_then(Value::as_i64).unwrap_or(0),
                                "status": status_of.get(&n).copied().unwrap_or(1),
                                "requested": requested.contains(&n),
                            })
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        if let Some(o) = out.as_object_mut() {
            o.insert("seasons".into(), Value::Array(seasons));
        }
    }
    out
}

/// A request from `GET /api/v1/request`: id, status (1 pending approval,
/// 2 approved, 3 declined, 4 failed, 5 completed), when, the media
/// (type, TMDB id, media status, Jellyfin id) and requested seasons. Titles
/// aren't in Seerr's list; the route fills them in.
pub fn slim_request(v: &Value) -> Option<Value> {
    let media = v.get("media")?;
    let kind = media
        .get("mediaType")
        .and_then(Value::as_str)
        .filter(|k| *k == "movie" || *k == "tv")?;
    let seasons: Vec<Value> = v
        .get("seasons")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|s| s.get("seasonNumber").cloned())
                .collect()
        })
        .unwrap_or_default();
    let mut mi = Map::new();
    media_info(&json!({ "mediaInfo": media }), &mut mi);
    Some(json!({
        "id": v.get("id")?.as_i64()?,
        "status": v.get("status").and_then(Value::as_i64).unwrap_or(1),
        "createdAt": v.get("createdAt").and_then(Value::as_str).unwrap_or(""),
        "type": kind,
        "tmdbId": media.get("tmdbId").and_then(Value::as_i64),
        "mediaStatus": mi.get("status").cloned().unwrap_or(Value::from(1)),
        "jellyfinId": mi.get("jellyfinId").cloned().unwrap_or(Value::Null),
        "seasons": seasons,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(tag: &str) -> DataStore {
        let base = std::env::temp_dir().join(format!(
            "mitch-lib-seerr-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(base.join("data")).unwrap();
        DataStore::open(&base, &base.join("data")).unwrap()
    }

    #[test]
    fn session_round_trip_is_sealed_and_stale_deletes_are_ignored() {
        let store = temp_store("session");
        let kr = KeyRing::for_tests([3u8; 32]);
        let e = "test1@example.com";
        let s = save_session(&store, &kr, e, "s%3Asecret-cookie.sig", 11).unwrap();
        assert_eq!(get_session(&store, &kr, e), Some(s.clone()));
        let raw: Vec<u8> = store
            .conn()
            .query_row("SELECT session_sealed FROM seerr_sessions", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(!raw.windows(13).any(|w| w == b"secret-cookie"));
        delete_session(&store, e, Some("older"));
        assert!(get_session(&store, &kr, e).is_some());
        delete_session(&store, e, Some(&s.ctx_id));
        assert!(get_session(&store, &kr, e).is_none());
    }

    #[test]
    fn cookie_and_query_and_images() {
        assert_eq!(
            session_cookie([
                "other=1; Path=/",
                "connect.sid=s%3Aabc.def; Path=/; Expires=Wed; HttpOnly"
            ])
            .as_deref(),
            Some("s%3Aabc.def")
        );
        assert_eq!(session_cookie(["connect.sid=; Path=/"]), None);
        assert_eq!(
            encode_query("dune part two&x=1"),
            "dune%20part%20two%26x%3D1"
        );
        assert_eq!(encode_query("amélie"), "am%C3%A9lie");
        assert!(valid_image_path("w300", "d5NXSklXo0qyIYkgV94XAgMIckC.jpg"));
        assert!(!valid_image_path("w300", "../etc/passwd"));
        assert!(!valid_image_path("w300", "a/b.jpg"));
        assert!(!valid_image_path("w9999", "abc.jpg"));
        assert!(!valid_image_path("w300", "abc.svg"));
    }

    #[test]
    fn results_and_details_are_slimmed() {
        let page = json!({"page": 1, "totalPages": 3, "results": [
            {"id": 438631, "mediaType": "movie", "title": "Dune", "releaseDate": "2021-09-15",
             "posterPath": "/d5NX.jpg", "overview": "o", "mediaInfo": {"status": 5, "jellyfinMediaId": "ac41ad2e83814116102bb397c58b8621"}},
            {"id": 1, "mediaType": "person", "name": "Someone"},
            {"id": 2, "mediaType": "tv", "name": "Show", "firstAirDate": "2020-01-01", "posterPath": "../x"}
        ]});
        let s = slim_page(&page);
        let r = s["results"].as_array().unwrap();
        assert_eq!(r.len(), 2, "people dropped");
        assert_eq!(r[0]["title"], "Dune");
        assert_eq!(r[0]["year"], 2021);
        assert_eq!(r[0]["poster"], "d5NX.jpg");
        assert_eq!(r[0]["status"], 5);
        assert_eq!(r[0]["jellyfinId"], "ac41ad2e83814116102bb397c58b8621");
        assert_eq!(r[1]["poster"], Value::Null, "bad image path dropped");
        assert_eq!(r[1]["status"], 1);

        let tv = json!({"id": 5, "name": "Show", "seasons": [
            {"seasonNumber": 0, "name": "Specials", "episodeCount": 2},
            {"seasonNumber": 1, "name": "Season 1", "episodeCount": 10},
            {"seasonNumber": 2, "name": "Season 2", "episodeCount": 8},
            {"seasonNumber": 3, "name": "Season 3", "episodeCount": 8}
        ], "mediaInfo": {"status": 4, "seasons": [{"seasonNumber": 1, "status": 5}],
            "requests": [
                {"status": 2, "seasons": [{"seasonNumber": 2}]},
                {"status": 3, "seasons": [{"seasonNumber": 3}]}
            ]}});
        let d = slim_details("tv", &tv);
        let seasons = d["seasons"].as_array().unwrap();
        assert_eq!(seasons.len(), 3, "specials hidden");
        assert_eq!(seasons[0]["status"], 5);
        assert_eq!(seasons[1]["requested"], true);
        assert_eq!(
            seasons[2]["requested"], false,
            "declined can be requested again"
        );
        assert_eq!(d["type"], "tv");
    }

    #[test]
    fn requests_are_slimmed() {
        let r = json!({"id": 9, "status": 1, "createdAt": "2026-11-30T00:00:00.000Z",
            "media": {"mediaType": "tv", "tmdbId": 42, "status": 2},
            "seasons": [{"seasonNumber": 1}, {"seasonNumber": 2}],
            "requestedBy": {"email": "someone@example.com"}});
        let s = slim_request(&r).unwrap();
        assert_eq!(s["id"], 9);
        assert_eq!(s["tmdbId"], 42);
        assert_eq!(s["seasons"], json!([1, 2]));
        assert!(s.get("requestedBy").is_none());
    }
}
