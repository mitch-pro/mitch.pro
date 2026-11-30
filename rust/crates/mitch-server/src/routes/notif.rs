//! Notification gating (server.js:2208-2237): quiet hours and the
//! `notifAllowed` master gate. Web push itself lives in `push.rs`.

use crate::routes::me::notifications::get_notif_prefs;
use crate::state::AppState;
use mitch_lib::jsval;
use mitch_lib::school::now_millis;
use serde_json::{json, Value};

/// `notifQuietNow(p)` (server.js:2212-2232).
pub(crate) fn notif_quiet_now(p: &Value) -> bool {
    if !jsval::truthy(p) || !jsval::truthy(&jsval::or(p.get("quietEnabled"), json!(false))) {
        return false;
    }
    let parse = |raw: Option<&Value>| -> Option<i64> {
        // /^(\d{1,2}):(\d{2})$/ — applied to String(s || '').
        let gate = jsval::or(raw, json!(""));
        let s = jsval::string(&gate);
        let b = s.as_bytes();
        let colon = b.iter().position(|&c| c == b':')?;
        let (h, m) = (&b[..colon], &b[colon + 1..]);
        if h.is_empty() || h.len() > 2 || m.len() != 2 {
            return None;
        }
        if !h.iter().all(|c| c.is_ascii_digit()) || !m.iter().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let hh: i64 = std::str::from_utf8(h).ok()?.parse().ok()?;
        let mm: i64 = std::str::from_utf8(m).ok()?.parse().ok()?;
        let v = hh * 60 + mm;
        if (0..1440).contains(&v) {
            Some(v)
        } else {
            None
        }
    };
    let (Some(start), Some(end)) = (parse(p.get("quietStart")), parse(p.get("quietEnd"))) else {
        return false;
    };
    if start == end {
        return false;
    }
    // Number.isFinite(p.tzOffset) ? clamp(round(tzOffset)) : 0.
    let tz = p.get("tzOffset").cloned().unwrap_or(Value::Null);
    let off = match &tz {
        Value::Number(n) => n
            .as_f64()
            .filter(|f| f.is_finite())
            .map(|f| (f.round() as i64).clamp(-840, 840))
            .unwrap_or(0),
        _ => 0,
    };
    // tzOffset uses the JS Date convention (minutes to ADD to local to get
    // UTC), so local minutes-of-day = utc minutes-of-day - tzOffset.
    let utc_min = (now_millis() / 60_000) % 1440;
    let local_min = ((utc_min - off) % 1440 + 1440) % 1440;
    if start < end {
        local_min >= start && local_min < end
    } else {
        // Window wraps midnight.
        local_min >= start || local_min < end
    }
}

/// `notifAllowed(norm, key)` (server.js:2233-2237) — category off OR inside
/// quiet hours. Only an explicit `false` blocks.
pub(crate) fn notif_allowed(state: &AppState, norm: &str, key: &str) -> bool {
    let p = get_notif_prefs(state, norm);
    if p.get(key) == Some(&Value::Bool(false)) {
        return false;
    }
    !notif_quiet_now(&p)
}
