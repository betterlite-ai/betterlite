use chrono::{DateTime, Utc};

// LiteLLM's inline fromisoformat check: a value Python cannot parse, or a naive one, reads as live
pub(crate) fn expires_before_now(expires_at: Option<&str>, now: DateTime<Utc>) -> bool {
    let Some(text) = expires_at else {
        return false;
    };
    DateTime::parse_from_rfc3339(text).is_ok_and(|expires| expires.to_utc() < now)
}
