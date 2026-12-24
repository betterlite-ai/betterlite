use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_router::retry_policy::retry_after::parse_retry_after;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;

// _get_retry_after_from_exception_header: whole seconds, or the seconds until an HTTP date; None where LiteLLM answers -1
#[must_use]
pub(crate) fn retry_after_seconds(
    headers: Option<&ResponseHeaders>,
    now: SystemTime,
) -> Option<i64> {
    let value = headers?.get("retry-after")?;
    let parsed = parse_retry_after(value.as_bytes()).ok()?;
    let since_epoch = now.duration_since(UNIX_EPOCH).ok()?;
    let now_unix_millis = i64::try_from(since_epoch.as_millis()).ok()?;
    Some(parsed.seconds_until(now_unix_millis))
}
