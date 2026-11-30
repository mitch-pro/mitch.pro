//! Jellyfin accounts linked to site accounts (`jellyfin_accounts` table), the
//! encrypted credential handoff used to link them, and the pure helpers the
//! `/api/jellyfin/*` routes use to talk to the Jellyfin server safely.
//! See `docs/jellyfin.md` for the whole design.
//!
//! # Who can use it
//!
//! Only accounts the owner has granted access (`jellyfin_access` table), plus
//! the owners themselves. Everyone else gets a 404 for the page and 403
//! `no_access` from the API, and the nav links stay hidden. Revoking access
//! also removes the account's Jellyfin sign-in.
//!
//! # What is stored
//!
//! One row per site account: which Jellyfin server it was linked against
//! (`server_url`), the Jellyfin user id and name, the device id this site uses
//! for that user, and the Jellyfin access token sealed with the master key
//! (`KeyRing::seal`, purpose [`TOKEN_PURPOSE`], context = the row's device id,
//! so the row can follow an email change and a token can't be moved to another
//! row). The username and password are kept as the user chose ([`StoreMode`],
//! `jellyfin_credentials`): sealed with the master key like saves, encrypted
//! under a key from their passphrase, or not at all. Watch history and resume
//! points live in Jellyfin itself; this site keeps no record of what anyone
//! watches.
//!
//! # Credential handoff
//!
//! The browser encrypts `{username, password, store, passphrase?, ts}` to this
//! process's
//! [`TransportKey`] (ECDH P-256 → HKDF-SHA256 → AES-256-GCM, all WebCrypto
//! primitives) before sending it, so the password is only readable inside the
//! app server: not in the TLS-terminating proxy, request logs, or anything
//! else between the page and this process.

use crate::data::DataStore;
use crate::keyring::KeyRing;
use aes_gcm::aead::generic_array::GenericArray;
use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit};
use base64::Engine;
use hmac::{Hmac, Mac};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// `KeyRing` purpose for sealed Jellyfin access tokens.
pub const TOKEN_PURPOSE: &str = "jellyfin-token-v1";
/// Environment variable naming the Jellyfin server (e.g. `https://media.example.com`).
pub const URL_ENV: &str = "JELLYFIN_URL";

const HKDF_SALT: &[u8] = b"mitch.pro jellyfin credentials v1";
const HANDOFF_AAD: &[u8] = b"jellyfin-link-v1";
/// How old an encrypted sign-in may be, in milliseconds.
pub const HANDOFF_MAX_AGE_MS: i64 = 5 * 60 * 1000;

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ── Configuration ───────────────────────────────────────────────────────────

/// The configured Jellyfin server, from [`URL_ENV`]. `None` when unset or not
/// a plain http(s) origin (with an optional path prefix).
pub fn base_url() -> Option<String> {
    normalize_base_url(&std::env::var(URL_ENV).unwrap_or_default())
}

/// Validates a server URL and strips any trailing slash. Only `http`/`https`,
/// no credentials, query or fragment.
pub fn normalize_base_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let u = url::Url::parse(raw).ok()?;
    if !matches!(u.scheme(), "http" | "https")
        || u.host_str().is_none_or(str::is_empty)
        || !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some()
    {
        return None;
    }
    Some(u.as_str().trim_end_matches('/').to_string())
}

/// The host part of a base URL, for display.
pub fn display_host(base: &str) -> String {
    url::Url::parse(base)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default()
}

// ── Access ──────────────────────────────────────────────────────────────────

/// Whether the account may use the Jellyfin client: an owner, or granted by one.
pub fn has_access(store: &DataStore, email: &str) -> bool {
    if email.is_empty() {
        return false;
    }
    let norm = crate::auth::normalize_email(email);
    if crate::auth::is_owner_email(store, &norm) {
        return true;
    }
    store
        .conn()
        .query_row(
            "SELECT 1 FROM jellyfin_access WHERE email = ?1",
            rusqlite::params![norm],
            |_| Ok(()),
        )
        .is_ok()
}

/// Accounts granted access, `(email, granted_by, granted_at)`, newest first.
pub fn access_list(store: &DataStore) -> Vec<(String, String, i64)> {
    let conn = store.conn();
    let Ok(mut stmt) = conn.prepare(
        "SELECT email, granted_by_email, granted_at FROM jellyfin_access ORDER BY granted_at DESC",
    ) else {
        return Vec::new();
    };
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
}

/// Grants access to `email` (normalized), recording who granted it.
pub fn grant_access(store: &DataStore, email: &str, by: &str) -> rusqlite::Result<()> {
    store.conn().execute(
        "INSERT INTO jellyfin_access (email, granted_by_email, granted_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(email) DO NOTHING",
        rusqlite::params![crate::auth::normalize_email(email), by, now_millis()],
    )?;
    Ok(())
}

/// Revokes access and deletes the account's stored sign-in, saved credentials
/// and Seerr session, whether or not they can be decrypted. The caller revokes
/// the tokens upstream.
pub fn revoke_access(store: &DataStore, email: &str) {
    let norm = crate::auth::normalize_email(email);
    let conn = store.conn();
    let _ = conn.execute(
        "DELETE FROM jellyfin_access WHERE email = ?1",
        rusqlite::params![norm],
    );
    for table in [
        "jellyfin_accounts",
        "jellyfin_credentials",
        "seerr_sessions",
    ] {
        let _ = conn.execute(
            &format!("DELETE FROM {table} WHERE email = ?1 OR email = ?2"),
            rusqlite::params![norm, email],
        );
    }
}

// ── Linked accounts ─────────────────────────────────────────────────────────

/// A site account's Jellyfin sign-in, with the token decrypted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub email: String,
    pub server_url: String,
    pub user_id: String,
    pub username: String,
    pub device_id: String,
    pub token: String,
}

/// The account's link, or `None` when there is none or its token can't be
/// decrypted (treated as signed out).
pub fn get_link(store: &DataStore, keyring: &KeyRing, email: &str) -> Option<Link> {
    let conn = store.conn();
    let row = conn
        .query_row(
            "SELECT server_url, jellyfin_user_id, jellyfin_username, device_id, token_sealed
             FROM jellyfin_accounts WHERE email = ?1",
            rusqlite::params![email],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Vec<u8>>(4)?,
                ))
            },
        )
        .ok()?;
    drop(conn);
    let (server_url, user_id, username, device_id, sealed) = row;
    let token = keyring.open(TOKEN_PURPOSE, &device_id, &sealed).ok()?;
    Some(Link {
        email: email.to_string(),
        server_url,
        user_id,
        username,
        device_id,
        token: String::from_utf8(token).ok()?,
    })
}

/// Stores (or replaces) the account's link, sealing the token.
pub fn save_link(store: &DataStore, keyring: &KeyRing, link: &Link) -> rusqlite::Result<()> {
    let sealed = keyring.seal(TOKEN_PURPOSE, &link.device_id, link.token.as_bytes());
    store.conn().execute(
        "INSERT INTO jellyfin_accounts
           (email, server_url, jellyfin_user_id, jellyfin_username, device_id, token_sealed, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(email) DO UPDATE SET server_url = ?2, jellyfin_user_id = ?3,
           jellyfin_username = ?4, device_id = ?5, token_sealed = ?6, created_at = ?7",
        rusqlite::params![
            link.email,
            link.server_url,
            link.user_id,
            link.username,
            link.device_id,
            sealed,
            now_millis()
        ],
    )?;
    Ok(())
}

/// Removes the account's link, but only if it is still the sign-in made with
/// `device_id`. A request that was already in flight with an old token can
/// come back 401 after the user signed in again; it must not delete the new
/// sign-in.
pub fn delete_link(store: &DataStore, email: &str, device_id: &str) {
    let _ = store.conn().execute(
        "DELETE FROM jellyfin_accounts WHERE email = ?1 AND device_id = ?2",
        rusqlite::params![email, device_id],
    );
}

/// A fresh device id for a new sign-in. Jellyfin keys sessions and active
/// transcodes by device id, so each link gets its own.
pub fn new_device_id() -> String {
    format!("mitchpro-{}", crate::crypto::random_bytes_hex(16))
}

// ── Saved sign-in (username and password) ───────────────────────────────────

/// `KeyRing` purpose for credentials saved under [`StoreMode::Server`].
pub const CREDS_PURPOSE: &str = "jellyfin-credentials-v1";
const PASSPHRASE_AAD: &str = "jellyfin-credentials-passphrase-v1";

/// What is saved for an account: the mode and the Jellyfin username (not
/// secret; shown on the unlock form). The password is only in the sealed blob.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedSignIn {
    pub mode: StoreMode,
    pub username: String,
}

/// Why saved credentials couldn't be opened with a passphrase.
#[derive(Debug, PartialEq, Eq)]
pub enum UnlockError {
    /// Nothing saved under a passphrase.
    Missing,
    /// Wrong passphrase (or tampered data).
    Wrong,
}

/// 32-byte key from a passphrase: Argon2id with the crate's defaults
/// (19 MiB, 2 passes, 32-byte output), so a stolen database is slow to
/// brute-force. Same salt and passphrase always give the same key.
fn passphrase_key(passphrase: &str, salt: &[u8]) -> Option<[u8; 32]> {
    use argon2::password_hash::{PasswordHasher, SaltString};
    let salt = SaltString::encode_b64(salt).ok()?;
    let hash = argon2::Argon2::default()
        .hash_password(passphrase.as_bytes(), &salt)
        .ok()?;
    hash.hash?.as_bytes().try_into().ok()
}

/// Saves (or, for [`StoreMode::None`], removes) the account's credentials.
/// Server mode seals them with the master key, the same key and format as
/// saves (`KeyRing::seal`, purpose [`CREDS_PURPOSE`], context = a random id in
/// the row). Passphrase mode encrypts them with AES-256-GCM under
/// [`passphrase_key`] and a fresh salt; the passphrase itself is not kept.
pub fn save_credentials(
    store: &DataStore,
    keyring: &KeyRing,
    email: &str,
    creds: &Credentials,
) -> rusqlite::Result<()> {
    let plain =
        serde_json::json!({ "username": creds.username, "password": creds.password }).to_string();
    let cred_id = crate::crypto::random_bytes_hex(16);
    let (sealed, salt): (Vec<u8>, Vec<u8>) = match creds.store {
        StoreMode::None => {
            delete_credentials(store, email);
            return Ok(());
        }
        StoreMode::Server => (
            keyring.seal(CREDS_PURPOSE, &cred_id, plain.as_bytes()),
            Vec::new(),
        ),
        StoreMode::Passphrase => {
            let salt = crate::crypto::random_bytes(16);
            let key = creds
                .passphrase
                .as_deref()
                .and_then(|p| passphrase_key(p, &salt))
                .ok_or(rusqlite::Error::InvalidQuery)?;
            let nonce: [u8; 12] = rand::random();
            let aad = format!("{PASSPHRASE_AAD}:{cred_id}");
            let ct = Aes256Gcm::new(GenericArray::from_slice(&key))
                .encrypt(
                    GenericArray::from_slice(&nonce),
                    Payload {
                        msg: plain.as_bytes(),
                        aad: aad.as_bytes(),
                    },
                )
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
            let mut blob = nonce.to_vec();
            blob.extend_from_slice(&ct);
            (blob, salt)
        }
    };
    store.conn().execute(
        "INSERT INTO jellyfin_credentials (email, mode, username, cred_id, sealed, kdf_salt, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(email) DO UPDATE SET mode = ?2, username = ?3, cred_id = ?4, sealed = ?5,
           kdf_salt = ?6, updated_at = ?7",
        rusqlite::params![
            email,
            creds.store.as_str(),
            creds.username,
            cred_id,
            sealed,
            salt,
            now_millis()
        ],
    )?;
    Ok(())
}

/// The account's saved sign-in, if any.
pub fn saved_sign_in(store: &DataStore, email: &str) -> Option<SavedSignIn> {
    let (mode, username): (String, String) = store
        .conn()
        .query_row(
            "SELECT mode, username FROM jellyfin_credentials WHERE email = ?1",
            rusqlite::params![email],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()?;
    Some(SavedSignIn {
        mode: StoreMode::parse(&mode)?,
        username,
    })
}

fn credentials_row(store: &DataStore, email: &str) -> Option<(String, String, Vec<u8>, Vec<u8>)> {
    store
        .conn()
        .query_row(
            "SELECT mode, cred_id, sealed, kdf_salt FROM jellyfin_credentials WHERE email = ?1",
            rusqlite::params![email],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .ok()
}

fn parse_plain(plain: &[u8]) -> Option<(String, String)> {
    let v: Value = serde_json::from_slice(plain).ok()?;
    Some((
        v.get("username")?.as_str()?.to_string(),
        v.get("password")?.as_str()?.to_string(),
    ))
}

/// `(username, password)` saved under [`StoreMode::Server`]; `None` for any
/// other mode or if they can't be decrypted.
pub fn server_credentials(
    store: &DataStore,
    keyring: &KeyRing,
    email: &str,
) -> Option<(String, String)> {
    let (mode, cred_id, sealed, _) = credentials_row(store, email)?;
    if mode != StoreMode::Server.as_str() {
        return None;
    }
    parse_plain(&keyring.open(CREDS_PURPOSE, &cred_id, &sealed).ok()?)
}

/// `(username, password)` saved under [`StoreMode::Passphrase`], opened with
/// `passphrase`. Slow on purpose (Argon2id); run it off the async runtime.
pub fn unlock_credentials(
    store: &DataStore,
    email: &str,
    passphrase: &str,
) -> Result<(String, String), UnlockError> {
    let (mode, cred_id, blob, salt) = credentials_row(store, email).ok_or(UnlockError::Missing)?;
    if mode != StoreMode::Passphrase.as_str() || blob.len() < 12 + 16 {
        return Err(UnlockError::Missing);
    }
    let key = passphrase_key(passphrase, &salt).ok_or(UnlockError::Wrong)?;
    let aad = format!("{PASSPHRASE_AAD}:{cred_id}");
    let plain = Aes256Gcm::new(GenericArray::from_slice(&key))
        .decrypt(
            GenericArray::from_slice(&blob[..12]),
            Payload {
                msg: &blob[12..],
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| UnlockError::Wrong)?;
    parse_plain(&plain).ok_or(UnlockError::Wrong)
}

/// Forgets the account's saved credentials.
pub fn delete_credentials(store: &DataStore, email: &str) {
    let _ = store.conn().execute(
        "DELETE FROM jellyfin_credentials WHERE email = ?1",
        rusqlite::params![email],
    );
}

// ── Credential handoff (browser → this process) ─────────────────────────────

/// This process's ECDH key for the sign-in handoff. Generated at startup and
/// kept only in memory, so every deploy uses a new one.
pub struct TransportKey {
    secret: p256::SecretKey,
    public_raw: Vec<u8>,
    kid: String,
}

/// Why an encrypted sign-in was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum HandoffError {
    /// Encrypted to a different key (another server instance, or a restart):
    /// the browser should fetch the key again and retry.
    WrongKey,
    /// Malformed, tampered with, or too old.
    Invalid,
}

/// The decrypted sign-in.
#[derive(Debug, PartialEq, Eq)]
pub struct Credentials {
    pub username: String,
    pub password: String,
    /// How the user chose to keep these (`store` in the payload).
    pub store: StoreMode,
    /// Required for [`StoreMode::Passphrase`]; at least
    /// [`MIN_PASSPHRASE_LEN`] characters.
    pub passphrase: Option<String>,
}

/// How a user's Jellyfin username and password are kept (their choice at
/// sign-in). See docs/jellyfin.md, "Saved sign-in".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreMode {
    /// Sealed with the master key (the key saves use). The server signs back
    /// in by itself when a session expires.
    Server,
    /// Encrypted with a key derived from the user's passphrase, which is never
    /// stored. The server can't read them until the user enters it.
    Passphrase,
    /// Not kept. The user signs in again when a session expires.
    None,
}

impl StoreMode {
    pub fn as_str(self) -> &'static str {
        match self {
            StoreMode::Server => "server",
            StoreMode::Passphrase => "passphrase",
            StoreMode::None => "none",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "server" => Some(StoreMode::Server),
            "passphrase" => Some(StoreMode::Passphrase),
            "none" => Some(StoreMode::None),
            _ => None,
        }
    }
}

/// Shortest passphrase accepted for [`StoreMode::Passphrase`].
pub const MIN_PASSPHRASE_LEN: usize = 8;

impl TransportKey {
    pub fn generate() -> Self {
        use p256::elliptic_curve::sec1::ToEncodedPoint;
        let (secret, _) = crate::crypto::generate_p256_keypair();
        let public_raw = secret
            .public_key()
            .to_encoded_point(false)
            .as_bytes()
            .to_vec();
        let kid = crate::crypto::sha256_hex(&public_raw)[..16].to_string();
        Self {
            secret,
            public_raw,
            kid,
        }
    }

    pub fn kid(&self) -> &str {
        &self.kid
    }

    /// The uncompressed public point (65 bytes), base64.
    pub fn public_b64(&self) -> String {
        base64::engine::general_purpose::STANDARD.encode(&self.public_raw)
    }

    /// The AES key shared with the holder of `epk`: HKDF-SHA256 over the ECDH
    /// x coordinate, salt [`HKDF_SALT`], info = the key id. Matches WebCrypto's
    /// `deriveKey({name: 'HKDF', hash: 'SHA-256', salt, info})`.
    fn shared_key(&self, epk: &[u8]) -> Option<[u8; 32]> {
        use p256::elliptic_curve::point::AffineCoordinates;
        let peer = p256::PublicKey::from_sec1_bytes(epk).ok()?;
        let point = (peer.to_projective() * *self.secret.to_nonzero_scalar()).to_affine();
        let x = point.x();
        Some(hkdf_sha256_32(HKDF_SALT, &x, self.kid.as_bytes()))
    }

    /// Decrypts a sign-in sent as `{kid, epk, iv, ct}` (base64 fields).
    /// Decrypts any payload sent as `{kid, epk, iv, ct}` (base64 fields) and
    /// checks its `ts` is within [`HANDOFF_MAX_AGE_MS`] of `now_ms`.
    pub fn open_payload(&self, body: &Value, now_ms: i64) -> Result<Value, HandoffError> {
        let field = |k: &str| body.get(k).and_then(Value::as_str).unwrap_or("");
        if field("kid") != self.kid {
            return Err(HandoffError::WrongKey);
        }
        let b64 = |k: &str| {
            base64::engine::general_purpose::STANDARD
                .decode(field(k))
                .map_err(|_| HandoffError::Invalid)
        };
        let (epk, iv, ct) = (b64("epk")?, b64("iv")?, b64("ct")?);
        if iv.len() != 12 || ct.len() < 16 || ct.len() > 4096 {
            return Err(HandoffError::Invalid);
        }
        let key = self.shared_key(&epk).ok_or(HandoffError::Invalid)?;
        let cipher = Aes256Gcm::new(GenericArray::from_slice(&key));
        let plain = cipher
            .decrypt(
                GenericArray::from_slice(&iv),
                Payload {
                    msg: &ct,
                    aad: HANDOFF_AAD,
                },
            )
            .map_err(|_| HandoffError::Invalid)?;
        let v: Value = serde_json::from_slice(&plain).map_err(|_| HandoffError::Invalid)?;
        let ts = v.get("ts").and_then(Value::as_i64).unwrap_or(0);
        if (now_ms - ts).abs() > HANDOFF_MAX_AGE_MS {
            return Err(HandoffError::Invalid);
        }
        Ok(v)
    }

    /// A sign-in: `{username, password, store, passphrase?, ts}`. `store`
    /// defaults to `server`.
    pub fn open_credentials(&self, body: &Value, now_ms: i64) -> Result<Credentials, HandoffError> {
        let v = self.open_payload(body, now_ms)?;
        let username = v
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        // A missing password is refused, never defaulted. An empty one the
        // user typed is passed on: Jellyfin allows accounts without one.
        let password = v
            .get("password")
            .and_then(Value::as_str)
            .ok_or(HandoffError::Invalid)?
            .to_string();
        if username.is_empty() || username.len() > 256 || password.len() > 1024 {
            return Err(HandoffError::Invalid);
        }
        let store = match v.get("store").and_then(Value::as_str) {
            None => StoreMode::Server,
            Some(m) => StoreMode::parse(m).ok_or(HandoffError::Invalid)?,
        };
        let passphrase = match store {
            StoreMode::Passphrase => Some(passphrase_field(&v)?),
            _ => None,
        };
        Ok(Credentials {
            username,
            password,
            store,
            passphrase,
        })
    }

    /// A passphrase to unlock saved credentials: `{passphrase, ts}`.
    pub fn open_passphrase(&self, body: &Value, now_ms: i64) -> Result<String, HandoffError> {
        passphrase_field(&self.open_payload(body, now_ms)?)
    }

    /// Test/helper: what a browser does, for round-trip tests.
    #[cfg(test)]
    fn seal_for_tests(&self, plaintext: &[u8]) -> Value {
        use p256::elliptic_curve::sec1::ToEncodedPoint;
        let (eph, _) = crate::crypto::generate_p256_keypair();
        let epk = eph.public_key().to_encoded_point(false).as_bytes().to_vec();
        let ours = p256::PublicKey::from_sec1_bytes(&self.public_raw).unwrap();
        let point = {
            use p256::elliptic_curve::point::AffineCoordinates;
            (ours.to_projective() * *eph.to_nonzero_scalar())
                .to_affine()
                .x()
        };
        let key = hkdf_sha256_32(HKDF_SALT, &point, self.kid.as_bytes());
        let iv: [u8; 12] = rand::random();
        let ct = Aes256Gcm::new(GenericArray::from_slice(&key))
            .encrypt(
                GenericArray::from_slice(&iv),
                Payload {
                    msg: plaintext,
                    aad: HANDOFF_AAD,
                },
            )
            .unwrap();
        let e = base64::engine::general_purpose::STANDARD;
        serde_json::json!({ "kid": self.kid, "epk": e.encode(epk), "iv": e.encode(iv), "ct": e.encode(ct) })
    }
}

fn passphrase_field(v: &Value) -> Result<String, HandoffError> {
    let p = v
        .get("passphrase")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if p.chars().count() < MIN_PASSPHRASE_LEN || p.len() > 1024 {
        return Err(HandoffError::Invalid);
    }
    Ok(p)
}

/// HKDF-SHA256 (RFC 5869) with a 32-byte output: one expand block.
fn hkdf_sha256_32(salt: &[u8], ikm: &[u8], info: &[u8]) -> [u8; 32] {
    type H = Hmac<Sha256>;
    let mut ext = <H as Mac>::new_from_slice(salt).unwrap_or_else(|_| unreachable!());
    ext.update(ikm);
    let prk = ext.finalize().into_bytes();
    let mut exp = <H as Mac>::new_from_slice(&prk).unwrap_or_else(|_| unreachable!());
    exp.update(info);
    exp.update(&[1u8]);
    exp.finalize().into_bytes().into()
}

// ── Talking to Jellyfin ─────────────────────────────────────────────────────

/// The `Authorization` header Jellyfin expects from a client.
pub fn auth_header(device_id: &str, token: Option<&str>) -> String {
    let mut h = format!(
        "MediaBrowser Client=\"mitch.pro\", Device=\"mitch.pro\", DeviceId=\"{device_id}\", Version=\"1.0.0\""
    );
    if let Some(t) = token {
        h.push_str(&format!(", Token=\"{t}\""));
    }
    h
}

/// A Jellyfin item id, as 32 lowercase hex characters (Jellyfin accepts both
/// that and the dashed GUID form). `None` for anything else.
pub fn normalize_item_id(s: &str) -> Option<String> {
    let compact: String = s.chars().filter(|c| *c != '-').collect();
    let dashed_ok = s.len() == 32 || (s.len() == 36 && s.matches('-').count() == 4);
    if dashed_ok && compact.len() == 32 && compact.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(compact.to_ascii_lowercase())
    } else {
        None
    }
}

/// Whether `rest` (the part after `/videos/<id>/`) is an HLS file the player
/// may fetch: the master or variant playlist, or a segment.
pub fn hls_path_ok(rest: &str) -> bool {
    let safe = |s: &str| {
        !s.is_empty()
            && s.len() <= 64
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    match rest.split('/').collect::<Vec<_>>().as_slice() {
        [file] => matches!(*file, "master.m3u8" | "main.m3u8"),
        ["hls1", playlist, seg] => {
            safe(playlist)
                && seg
                    .rsplit_once('.')
                    .is_some_and(|(n, ext)| safe(n) && matches!(ext, "ts" | "mp4" | "m4s"))
        }
        _ => false,
    }
}

/// The query string to send upstream for an HLS request: drops anything that
/// could carry a token and pins `DeviceId` to this link's.
pub fn sanitize_hls_query(query: &str, device_id: &str) -> String {
    let mut out = url::form_urlencoded::Serializer::new(String::new());
    out.append_pair("DeviceId", device_id);
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        let lk = k.to_ascii_lowercase();
        if matches!(
            lk.as_str(),
            "deviceid" | "api_key" | "apikey" | "x-emby-token" | "x-mediabrowser-token" | "userid"
        ) {
            continue;
        }
        out.append_pair(&k, &v);
    }
    out.finish()
}

/// Keeps a playlist's URIs relative so every request comes back through this
/// server: any line pointing at an absolute URL or another path is dropped.
pub fn sanitize_playlist(body: &str) -> String {
    body.lines()
        .filter(|l| {
            let t = l.trim();
            t.starts_with('#') || t.is_empty() || !(t.contains("://") || t.starts_with('/'))
        })
        .map(|l| format!("{l}\n"))
        .collect()
}

/// Picks out what the page shows from a Jellyfin item, so server paths and
/// other internals never reach the browser.
pub fn slim_item(v: &Value) -> Value {
    let mut o = Map::new();
    let s = |k: &str| v.get(k).and_then(Value::as_str);
    if let Some(x) = s("Overview") {
        o.insert("Overview".into(), Value::from(plain_text(x)));
    }
    for k in [
        "Id",
        "Name",
        "Type",
        "SeriesName",
        "SeriesId",
        "SeasonId",
        "SeasonName",
        "OfficialRating",
        "CollectionType",
        "PremiereDate",
    ] {
        if let Some(x) = s(k) {
            o.insert(k.to_string(), Value::from(x));
        }
    }
    for k in [
        "IndexNumber",
        "ParentIndexNumber",
        "ProductionYear",
        "RunTimeTicks",
        "CommunityRating",
        "ChildCount",
    ] {
        if let Some(x) = v.get(k).filter(|x| x.is_number()) {
            o.insert(k.to_string(), x.clone());
        }
    }
    if let Some(b) = v.get("IsFolder").and_then(Value::as_bool) {
        o.insert("IsFolder".into(), Value::from(b));
    }
    if let Some(g) = v.get("Genres").and_then(Value::as_array) {
        let g: Vec<Value> = g
            .iter()
            .filter(|x| x.is_string())
            .take(6)
            .cloned()
            .collect();
        o.insert("Genres".into(), Value::Array(g));
    }
    // Poster: the item's own, else its series'.
    let id = s("Id").unwrap_or("");
    let has_primary = v.pointer("/ImageTags/Primary").is_some();
    let primary = if has_primary {
        Some(id)
    } else if v.get("SeriesPrimaryImageTag").is_some() {
        s("SeriesId")
    } else {
        None
    };
    o.insert(
        "PrimaryId".into(),
        primary.map(Value::from).unwrap_or(Value::Null),
    );
    let has_backdrop = v
        .get("BackdropImageTags")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    let backdrop = if has_backdrop {
        Some(id)
    } else if v
        .get("ParentBackdropImageTags")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        s("ParentBackdropItemId")
    } else {
        None
    };
    o.insert(
        "BackdropId".into(),
        backdrop.map(Value::from).unwrap_or(Value::Null),
    );
    if let Some(ud) = v.get("UserData") {
        let mut u = Map::new();
        for k in [
            "PlaybackPositionTicks",
            "PlayedPercentage",
            "UnplayedItemCount",
            "PlayCount",
        ] {
            if let Some(x) = ud.get(k).filter(|x| x.is_number()) {
                u.insert(k.to_string(), x.clone());
            }
        }
        if let Some(b) = ud.get("Played").and_then(Value::as_bool) {
            u.insert("Played".into(), Value::from(b));
        }
        if let Some(d) = ud.get("LastPlayedDate").and_then(Value::as_str) {
            u.insert("LastPlayedDate".into(), Value::from(d));
        }
        o.insert("UserData".into(), Value::Object(u));
    }
    Value::Object(o)
}

/// Overviews often carry HTML from metadata providers (`<i>`, `<br>`). The
/// page shows text only, so tags become plain text here: line breaks are kept,
/// other tags dropped, and the common entities decoded.
pub fn plain_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(i) = rest.find('<') {
        out.push_str(&rest[..i]);
        // Only `<` followed by a letter, `/` or `!` starts a tag.
        let starts_tag = rest[i + 1..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '/' || c == '!');
        if !starts_tag {
            out.push('<');
            rest = &rest[i + 1..];
            continue;
        }
        let Some(j) = rest[i..].find('>') else {
            out.push_str(&rest[i..]);
            rest = "";
            break;
        };
        let tag = rest[i + 1..i + j].trim().to_ascii_lowercase();
        let name = tag
            .trim_start_matches('/')
            .split([' ', '/'])
            .next()
            .unwrap_or("");
        if matches!(name, "br" | "p" | "div" | "li") && !out.ends_with('\n') && !out.is_empty() {
            out.push('\n');
        }
        rest = &rest[i + j + 1..];
    }
    out.push_str(rest);
    let out = out
        .replace("&nbsp;", " ")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    out.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Tidies the WebVTT Jellyfin makes from a subtitle track before the player
/// gets it. ASS subtitles (most anime) carry typesetting that the conversion
/// turns into plain cues:
///
/// - each layer of a sign (outline, shadow, text) becomes its own cue with the
///   same text and time, which the browser stacks on separate rows, so the line
///   shows twice with a gap;
/// - an animated sign becomes one cue per few frames, flickering;
/// - leftover override tags (`{=12}`, `{\an8}`) and vector drawings
///   (`m 0 0 l 100 0 ...`) show up as text.
///
/// So: tags are removed, drawing-only and empty cues dropped, and cues with the
/// same text and settings that overlap or follow on within 50 ms are merged
/// into one. Anything that doesn't parse as a cue is passed through unchanged.
pub fn clean_vtt(input: &str) -> String {
    struct Cue {
        start: u64,
        end: u64,
        settings: String,
        text: String,
    }
    let input = input.replace("\r\n", "\n");
    let mut blocks = input.split("\n\n");
    let header = blocks.next().unwrap_or("WEBVTT").trim_end().to_string();
    let mut cues: Vec<Cue> = Vec::new();
    let mut other: Vec<String> = Vec::new();
    for block in blocks {
        let lines: Vec<&str> = block.trim_matches('\n').lines().collect();
        let Some(ti) = lines.iter().position(|l| l.contains("-->")) else {
            if !block.trim().is_empty() {
                other.push(block.trim_matches('\n').to_string());
            }
            continue;
        };
        let (Some((a, rest)), true) = (lines[ti].split_once("-->"), ti <= 1) else {
            other.push(block.trim_matches('\n').to_string());
            continue;
        };
        let rest = rest.trim();
        let (b, settings) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let (Some(start), Some(end)) = (vtt_time(a.trim()), vtt_time(b.trim())) else {
            other.push(block.trim_matches('\n').to_string());
            continue;
        };
        let text: Vec<String> = lines[ti + 1..]
            .iter()
            .map(|l| strip_ass_tags(l))
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty() && !is_ass_drawing(l))
            .collect();
        if text.is_empty() || end <= start {
            continue;
        }
        cues.push(Cue {
            start,
            end,
            settings: settings.trim().to_string(),
            text: text.join("\n"),
        });
    }
    cues.sort_by_key(|c| (c.start, c.end));
    // Merge same text + settings that overlap or nearly touch. Keyed lookups
    // keep this linear even for long karaoke tracks.
    let mut out: Vec<Cue> = Vec::with_capacity(cues.len());
    let mut last: std::collections::HashMap<(String, String), usize> =
        std::collections::HashMap::new();
    for c in cues {
        let key = (c.text.clone(), c.settings.clone());
        if let Some(&i) = last.get(&key) {
            if c.start <= out[i].end + 50 {
                out[i].end = out[i].end.max(c.end);
                continue;
            }
        }
        last.insert(key, out.len());
        out.push(c);
    }
    let mut s = String::with_capacity(input.len());
    s.push_str(&header);
    s.push_str("\n\n");
    for o in other {
        s.push_str(&o);
        s.push_str("\n\n");
    }
    for c in out {
        s.push_str(&format!(
            "{} --> {}",
            fmt_vtt_time(c.start),
            fmt_vtt_time(c.end)
        ));
        if !c.settings.is_empty() {
            s.push(' ');
            s.push_str(&c.settings);
        }
        s.push('\n');
        s.push_str(&c.text);
        s.push_str("\n\n");
    }
    s
}

/// `hh:mm:ss.ttt` or `mm:ss.ttt` → milliseconds.
fn vtt_time(t: &str) -> Option<u64> {
    let (hms, frac) = t.split_once('.')?;
    let ms: u64 = format!("{frac:0<3}").get(..3)?.parse().ok()?;
    let parts: Vec<u64> = hms
        .split(':')
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    let secs = match parts.as_slice() {
        [h, m, s] => h * 3600 + m * 60 + s,
        [m, s] => m * 60 + s,
        _ => return None,
    };
    Some(secs * 1000 + ms)
}

fn fmt_vtt_time(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// Removes `{...}` ASS override blocks and turns `\h` / `\N` into text.
fn strip_ass_tags(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut depth = 0u32;
    for ch in line.chars() {
        match ch {
            '{' => depth += 1,
            '}' if depth > 0 => depth -= 1,
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out.replace("\\h", " ")
        .replace("\\N", " ")
        .replace("\\n", " ")
}

/// An ASS vector drawing: only drawing commands (`m n l b s p c`) and numbers,
/// starting with a move.
fn is_ass_drawing(line: &str) -> bool {
    let mut tokens = line.split_whitespace();
    if tokens.next() != Some("m") {
        return false;
    }
    let mut numbers = 0;
    for t in tokens {
        if matches!(t, "m" | "n" | "l" | "b" | "s" | "p" | "c") {
            continue;
        }
        if t.parse::<f64>().is_err() {
            return false;
        }
        numbers += 1;
    }
    numbers >= 2
}

/// `slim_item` over a Jellyfin list response (`{Items: [...]}` or a bare array).
pub fn slim_items(v: &Value) -> Value {
    let arr = v
        .get("Items")
        .and_then(Value::as_array)
        .or_else(|| v.as_array());
    Value::Array(
        arr.map(|a| a.iter().map(slim_item).collect())
            .unwrap_or_default(),
    )
}

/// A stable short hash, for log lines that must not contain an email.
pub fn log_id(email: &str) -> String {
    let d = Sha256::digest(email.as_bytes());
    d.iter().take(4).map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_store(tag: &str) -> DataStore {
        let base = std::env::temp_dir().join(format!(
            "mitch-lib-jellyfin-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(base.join("data")).unwrap();
        DataStore::open(&base, &base.join("data")).unwrap()
    }

    fn creds(store: StoreMode, passphrase: Option<&str>) -> Credentials {
        Credentials {
            username: "alice".into(),
            password: "hunter22".into(),
            store,
            passphrase: passphrase.map(str::to_string),
        }
    }

    #[test]
    fn saved_credentials_in_each_mode() {
        let store = temp_store("creds");
        let kr = KeyRing::for_tests([7u8; 32]);
        let raw = |s: &DataStore| -> Vec<u8> {
            s.conn()
                .query_row(
                    "SELECT sealed FROM jellyfin_credentials WHERE email = 'test1@example.com'",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        };
        let e = "test1@example.com";
        // Server mode: readable with the master key only.
        save_credentials(&store, &kr, e, &creds(StoreMode::Server, None)).unwrap();
        assert_eq!(
            saved_sign_in(&store, e),
            Some(SavedSignIn {
                mode: StoreMode::Server,
                username: "alice".into()
            })
        );
        assert!(!raw(&store).windows(8).any(|w| w == b"hunter22"));
        assert_eq!(
            server_credentials(&store, &kr, e),
            Some(("alice".into(), "hunter22".into()))
        );
        assert_eq!(
            server_credentials(&store, &KeyRing::for_tests([9u8; 32]), e),
            None
        );
        assert_eq!(
            unlock_credentials(&store, e, "whatever1"),
            Err(UnlockError::Missing)
        );
        // Passphrase mode: the master key can't read it; the passphrase can.
        save_credentials(
            &store,
            &kr,
            e,
            &creds(StoreMode::Passphrase, Some("correct horse")),
        )
        .unwrap();
        assert!(!raw(&store).windows(8).any(|w| w == b"hunter22"));
        assert_eq!(server_credentials(&store, &kr, e), None);
        assert_eq!(
            unlock_credentials(&store, e, "wrong horse"),
            Err(UnlockError::Wrong)
        );
        assert_eq!(
            unlock_credentials(&store, e, "correct horse"),
            Ok(("alice".into(), "hunter22".into()))
        );
        // None: nothing kept.
        save_credentials(&store, &kr, e, &creds(StoreMode::None, None)).unwrap();
        assert_eq!(saved_sign_in(&store, e), None);
        // Revoking access removes saved credentials too.
        save_credentials(&store, &kr, e, &creds(StoreMode::Server, None)).unwrap();
        revoke_access(&store, e);
        assert_eq!(saved_sign_in(&store, e), None);
    }

    #[test]
    fn access_grant_and_revoke() {
        let store = temp_store("access");
        assert!(!has_access(&store, "test1@example.com"));
        assert!(!has_access(&store, ""));
        grant_access(&store, "Test1@Example.com", "test2@example.com").unwrap();
        grant_access(&store, "test1@example.com", "test3@example.com").unwrap();
        assert!(has_access(&store, "test1@example.com"));
        let list = access_list(&store);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].1, "test2@example.com");
        revoke_access(&store, "test1@example.com");
        assert!(!has_access(&store, "test1@example.com"));
        assert!(access_list(&store).is_empty());
    }

    #[test]
    fn base_url_validation() {
        assert_eq!(
            normalize_base_url("https://media.example.com/").as_deref(),
            Some("https://media.example.com")
        );
        assert_eq!(
            normalize_base_url("http://10.0.0.5:8096/jf").as_deref(),
            Some("http://10.0.0.5:8096/jf")
        );
        assert_eq!(normalize_base_url(""), None);
        assert_eq!(normalize_base_url("ftp://x.example"), None);
        assert_eq!(normalize_base_url("https://u:p@media.example.com"), None);
        assert_eq!(normalize_base_url("https://x.example/?a=1"), None);
        assert_eq!(
            display_host("https://media.example.com:8920"),
            "media.example.com"
        );
    }

    #[test]
    fn link_round_trip_seals_token() {
        let store = temp_store("link");
        let kr = KeyRing::for_tests([7u8; 32]);
        assert!(get_link(&store, &kr, "test1@example.com").is_none());
        let link = Link {
            email: "test1@example.com".into(),
            server_url: "https://media.example.com".into(),
            user_id: "u1".into(),
            username: "alice".into(),
            device_id: new_device_id(),
            token: "secret-token".into(),
        };
        save_link(&store, &kr, &link).unwrap();
        assert_eq!(
            get_link(&store, &kr, "test1@example.com"),
            Some(link.clone())
        );
        let raw: Vec<u8> = store
            .conn()
            .query_row(
                "SELECT token_sealed FROM jellyfin_accounts WHERE email = 'test1@example.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!raw.windows(12).any(|w| w == b"secret-token"));
        // A different key can't read it: treated as signed out.
        assert!(get_link(&store, &KeyRing::for_tests([8u8; 32]), "test1@example.com").is_none());
        // A stale request for an older sign-in leaves the current one alone.
        delete_link(&store, "test1@example.com", "some-older-device");
        assert!(get_link(&store, &kr, "test1@example.com").is_some());
        delete_link(&store, "test1@example.com", &link.device_id);
        assert!(get_link(&store, &kr, "test1@example.com").is_none());
    }

    #[test]
    fn handoff_round_trip_and_refusals() {
        let k = TransportKey::generate();
        let now = 1_700_000_000_000i64;
        let body = k.seal_for_tests(
            json!({"username": " bob ", "password": "pw", "ts": now})
                .to_string()
                .as_bytes(),
        );
        assert_eq!(
            k.open_credentials(&body, now + 1000),
            Ok(Credentials {
                username: "bob".into(),
                password: "pw".into(),
                store: StoreMode::Server,
                passphrase: None,
            })
        );
        // Passphrase mode needs a passphrase of at least 8 characters.
        let pp = |p: &str| {
            k.seal_for_tests(
                json!({"username": "bob", "password": "pw", "store": "passphrase", "passphrase": p, "ts": now})
                    .to_string()
                    .as_bytes(),
            )
        };
        assert_eq!(
            k.open_credentials(&pp("short"), now),
            Err(HandoffError::Invalid)
        );
        let ok = k.open_credentials(&pp("long enough"), now).unwrap();
        assert_eq!(ok.store, StoreMode::Passphrase);
        assert_eq!(ok.passphrase.as_deref(), Some("long enough"));
        let bad_mode = k.seal_for_tests(
            json!({"username": "bob", "password": "pw", "store": "cloud", "ts": now})
                .to_string()
                .as_bytes(),
        );
        assert_eq!(
            k.open_credentials(&bad_mode, now),
            Err(HandoffError::Invalid)
        );
        let no_password =
            k.seal_for_tests(json!({"username": "bob", "ts": now}).to_string().as_bytes());
        assert_eq!(
            k.open_credentials(&no_password, now),
            Err(HandoffError::Invalid)
        );
        // Too old.
        assert_eq!(
            k.open_credentials(&body, now + HANDOFF_MAX_AGE_MS + 1),
            Err(HandoffError::Invalid)
        );
        // Another instance's key.
        let other = TransportKey::generate();
        assert_eq!(
            other.open_credentials(&body, now),
            Err(HandoffError::WrongKey)
        );
        // Tampered ciphertext.
        let mut bad = body.clone();
        let ct = bad["ct"].as_str().unwrap().to_string();
        let mut bytes = base64::engine::general_purpose::STANDARD
            .decode(ct)
            .unwrap();
        bytes[0] ^= 1;
        bad["ct"] = Value::from(base64::engine::general_purpose::STANDARD.encode(bytes));
        assert_eq!(k.open_credentials(&bad, now), Err(HandoffError::Invalid));
        // Empty username.
        let empty = k.seal_for_tests(
            json!({"username": "", "password": "x", "ts": now})
                .to_string()
                .as_bytes(),
        );
        assert_eq!(k.open_credentials(&empty, now), Err(HandoffError::Invalid));
    }

    #[test]
    fn hkdf_matches_rfc5869_case_1_prefix() {
        // RFC 5869 A.1: IKM 22×0x0b, salt 0x00..0x0c, info 0xf0..0xf9.
        let ikm = [0x0bu8; 22];
        let salt: Vec<u8> = (0u8..=0x0c).collect();
        let info: Vec<u8> = (0xf0u8..=0xf9).collect();
        let okm = hkdf_sha256_32(&salt, &ikm, &info);
        let hex: String = okm.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf"
        );
    }

    #[test]
    fn item_ids() {
        assert_eq!(
            normalize_item_id("AC41AD2E83814116102BB397C58B8621").as_deref(),
            Some("ac41ad2e83814116102bb397c58b8621")
        );
        assert_eq!(
            normalize_item_id("ac41ad2e-8381-4116-102b-b397c58b8621").as_deref(),
            Some("ac41ad2e83814116102bb397c58b8621")
        );
        assert_eq!(normalize_item_id("../../Users"), None);
        assert_eq!(normalize_item_id("ac41ad2e8381411610"), None);
        assert_eq!(normalize_item_id("zc41ad2e83814116102bb397c58b8621"), None);
    }

    #[test]
    fn hls_paths() {
        assert!(hls_path_ok("master.m3u8"));
        assert!(hls_path_ok("main.m3u8"));
        assert!(hls_path_ok("hls1/main/0.ts"));
        assert!(hls_path_ok("hls1/main/12.mp4"));
        assert!(!hls_path_ok("stream"));
        assert!(!hls_path_ok("../../Users/me"));
        assert!(!hls_path_ok("hls1/../0.ts"));
        assert!(!hls_path_ok("hls1/main/0.exe"));
        assert!(!hls_path_ok("hls1/main/0.ts/x"));
    }

    #[test]
    fn hls_query_drops_tokens_and_pins_device() {
        let q = sanitize_hls_query(
            "DeviceId=evil&api_key=t&ApiKey=t&MediaSourceId=abc&PlaySessionId=p&UserId=x",
            "mine",
        );
        assert_eq!(q, "DeviceId=mine&MediaSourceId=abc&PlaySessionId=p");
    }

    #[test]
    fn playlist_keeps_only_relative_uris() {
        let p = "#EXTM3U\n#EXTINF:9.6,\nhls1/main/0.ts?a=1\nhttps://evil/x.ts\n/videos/y/0.ts\n";
        assert_eq!(
            sanitize_playlist(p),
            "#EXTM3U\n#EXTINF:9.6,\nhls1/main/0.ts?a=1\n"
        );
    }

    #[test]
    fn vtt_layers_frames_and_debris_are_cleaned() {
        let vtt = "WEBVTT\n\n\
00:01:00.000 --> 00:01:00.050\n{=16}Physical Beauty\n\n\
00:01:00.000 --> 00:01:00.050\n{=17}Physical Beauty\n\n\
00:01:00.050 --> 00:01:00.100\n{=16}Physical Beauty\n\n\
00:01:00.050 --> 00:01:00.100\n{=17}Physical Beauty\n\n\
00:00:59.000 --> 00:01:02.000\nHello there\n\n\
00:00:10.000 --> 00:00:12.000\n{=62=63}m -111 -68.5 l 110 -9.5 111 68.5\n\n\
00:00:20.000 --> 00:00:22.000 line:20%\nTop line\n\n\
00:00:21.000 --> 00:00:23.000\nTop line\n\n\
00:00:30.000 --> 00:00:31.000\n{\\an8}\n\n\
05:00.500 --> 05:01.000\nShort form\n\n";
        let out = clean_vtt(vtt);
        assert_eq!(
            out,
            "WEBVTT\n\n\
00:00:20.000 --> 00:00:22.000 line:20%\nTop line\n\n\
00:00:21.000 --> 00:00:23.000\nTop line\n\n\
00:00:59.000 --> 00:01:02.000\nHello there\n\n\
00:01:00.000 --> 00:01:00.100\nPhysical Beauty\n\n\
00:05:00.500 --> 00:05:01.000\nShort form\n\n"
        );
        // Not a drawing: ordinary text starting with "m".
        assert!(!is_ass_drawing("m 2 apples"));
        assert!(is_ass_drawing("m 0 0 l 10 0 10 10"));
    }

    #[test]
    fn overview_html_becomes_text() {
        assert_eq!(
            plain_text("<i>Do they?</i> <br><br> Taiki &amp; Chinatsu<br/>(Source: TMS)"),
            "Do they?\nTaiki & Chinatsu\n(Source: TMS)"
        );
        assert_eq!(plain_text("a < b and <b>c</b>"), "a < b and c");
        assert_eq!(plain_text("x &lt;script&gt;"), "x <script>");
    }

    #[test]
    fn slim_item_drops_internals_and_picks_images() {
        let ep = json!({
            "Id": "e1", "Name": "Pilot", "Type": "Episode", "SeriesId": "s1",
            "SeriesPrimaryImageTag": "t", "ParentBackdropItemId": "s1",
            "ParentBackdropImageTags": ["b"], "Path": "/srv/media/x.mkv",
            "IndexNumber": 1, "UserData": {"PlaybackPositionTicks": 5, "Played": false, "Key": "k"}
        });
        let s = slim_item(&ep);
        assert!(s.get("Path").is_none());
        assert_eq!(s["PrimaryId"], "s1");
        assert_eq!(s["BackdropId"], "s1");
        assert_eq!(s["UserData"]["PlaybackPositionTicks"], 5);
        assert!(s["UserData"].get("Key").is_none());
        let mv = json!({"Id": "m1", "ImageTags": {"Primary": "x"}, "BackdropImageTags": []});
        assert_eq!(slim_item(&mv)["PrimaryId"], "m1");
        assert_eq!(slim_item(&mv)["BackdropId"], Value::Null);
    }
}
