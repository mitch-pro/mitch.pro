//! `/api/admin/jellyfin-access`: who may use the Jellyfin client (owner only).
//! See `docs/jellyfin.md`.
//!
//! - `GET` lists the accounts granted access.
//! - `POST {email, active}` grants (`active: true`) or revokes access. `email`
//!   may also be a username (`resolve_admin_target`). Revoking also removes the
//!   account's Jellyfin sign-in and revokes its token at Jellyfin.
//!
//! The POST is a sensitive admin action (`is_sensitive_admin_action`), so it
//! needs the passphrase itself, not just the unlock cookie. Owners always have
//! access and don't need a grant.

use super::{forbidden, AdminCtx, Resp};
use crate::state::AppState;
use axum::http::Method;
use mitch_lib::jellyfin as jf;
use serde_json::{json, Value};
use std::sync::Arc;

const PATH: &str = "/api/admin/jellyfin-access";

fn list(state: &AppState) -> Value {
    let rows: Vec<Value> = jf::access_list(&state.store)
        .into_iter()
        .map(|(email, by, at)| json!({ "email": email, "grantedBy": by, "grantedAt": at }))
        .collect();
    json!({ "accounts": rows })
}

pub fn handle(
    state: &Arc<AppState>,
    method: &Method,
    path: &str,
    body: &Value,
    ctx: &AdminCtx,
) -> Resp {
    if path != PATH {
        return None;
    }
    if !ctx.is_owner(state) {
        return Some(forbidden());
    }
    if *method == Method::GET {
        return Some(crate::errors::json_resp(200, list(state)));
    }
    if *method != Method::POST {
        return None;
    }
    let raw = body
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let target = super::resolve_admin_target(state, raw);
    if target.is_empty() || !target.contains('@') {
        return Some(crate::errors::json_resp(
            400,
            json!({ "error": "Enter an email or username." }),
        ));
    }
    let active = body.get("active").and_then(Value::as_bool) != Some(false);
    let actor = ctx.email(state);
    if active {
        if jf::grant_access(&state.store, &target, &actor).is_err() {
            return Some(crate::errors::json_resp(
                500,
                json!({ "error": "Couldn't save that." }),
            ));
        }
    } else {
        crate::routes::jellyfin::revoke_access(state, &target);
    }
    mitch_lib::admin::log_admin_action(
        &state.store,
        &state.cfg.data_dir,
        &actor,
        if active {
            "grant_jellyfin_access"
        } else {
            "revoke_jellyfin_access"
        },
        json!({ "target": target }),
    );
    let mut out = list(state);
    out["ok"] = Value::from(true);
    Some(crate::errors::json_resp(200, out))
}
