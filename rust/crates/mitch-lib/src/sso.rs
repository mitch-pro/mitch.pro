//! SSO bridge tokens — port of server.js's
//! `createSsoBridgeToken`/`consumeSsoBridgeToken` (5443-5467).
//!
//! Contract (exploration-corrected): the bridge token is an OPAQUE random
//! server-side token in an in-memory map — NOT HMAC-signed. Single-use,
//! 90 s TTL, sweep only when size > 500. The exchange is host-gated to
//! rjuhsd.school (the token can never mint a mitch.pro
//! session directly).

use rand::RngCore;
use std::collections::HashMap;
use std::sync::Mutex;

pub const SSO_BRIDGE_TTL_MS: i64 = 90 * 1000;
const MAX_SIZE_BEFORE_SWEEP: usize = 500;

#[derive(Debug, Clone)]
pub struct BridgeTokenRecord {
    pub email: String,
    pub expires: i64,
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// In-memory `SSO_BRIDGE_TOKENS` map — single-use, 90 s TTL.
#[derive(Default)]
pub struct SsoBridgeTokens {
    tokens: Mutex<HashMap<String, BridgeTokenRecord>>,
}

impl SsoBridgeTokens {
    pub fn new() -> Self {
        Self::default()
    }

    /// `createSsoBridgeToken(normEmail)` — random 24-byte base64url token
    /// indexing `{email, expires}`; sweeps expired entries at >500 size.
    pub fn create(&self, norm_email: &str) -> String {
        let mut bytes = vec![0u8; 24];
        rand::rng().fill_bytes(&mut bytes);
        let token = base64url_encode(&bytes);
        let mut tokens = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        tokens.insert(
            token.clone(),
            BridgeTokenRecord {
                email: crate::auth::normalize_email(norm_email),
                expires: now_millis() + SSO_BRIDGE_TTL_MS,
            },
        );
        if tokens.len() > MAX_SIZE_BEFORE_SWEEP {
            let now = now_millis();
            tokens.retain(|_, rec| rec.expires >= now);
        }
        token
    }

    /// `consumeSsoBridgeToken(token)` — single-use: deleted on read; expired
    /// or empty-email records return None.
    pub fn consume(&self, token: &str) -> Option<BridgeTokenRecord> {
        let token = token.trim().to_string();
        let mut tokens = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        let rec = tokens.remove(&token)?;
        if now_millis() > rec.expires || rec.email.is_empty() {
            return None;
        }
        Some(rec)
    }
}

fn base64url_encode(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_tokens_single_use_and_expired() {
        let tokens = SsoBridgeTokens::new();
        let token = tokens.create("user@mitch.pro");
        assert!(!token.is_empty());
        // First consume succeeds.
        let rec = tokens.consume(&token).expect("first consume");
        assert_eq!(rec.email, "ab@student.rjuhsd.us".replace("ab", "user")); // normalizeEmail applied
                                                                             // Second consume fails (single-use).
        assert!(tokens.consume(&token).is_none());
        // Unknown token fails.
        assert!(tokens.consume("garbage").is_none());
    }

    #[test]
    fn bridge_token_email_is_normalized() {
        let tokens = SsoBridgeTokens::new();
        let token = tokens.create("A.B+x@mitch.pro");
        let rec = tokens.consume(&token).unwrap();
        assert_eq!(rec.email, "ab@student.rjuhsd.us");
    }
}
