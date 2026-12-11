use betterlite_server_base::json_body::BodyError;
use chrono::{DateTime, Utc};
use speedate::{Date, DateTime as ParsedDateTime, DateTimeConfig, TimeConfig};
// speedate's public type retains its upstream name; use a shorter local name.
// ast-grep-ignore: no-long-names
use speedate::MicrosecondsPrecisionOverflowBehavior as PrecisionOverflow;

pub(in crate::prompt_cache_routes) fn datetime(
    raw: Option<&str>,
    name: &str,
) -> Result<DateTime<Utc>, BodyError> {
    let text =
        raw.ok_or_else(|| BodyError::value_error(&["query", name], "Field required".to_owned()))?;
    let precision = TimeConfig::builder()
        .microseconds_precision_overflow_behavior(PrecisionOverflow::Truncate)
        .build();
    let config = DateTimeConfig::builder().time_config(precision).build();
    let parsed = ParsedDateTime::parse_str_with_config(text, &config)
        .or_else(|_error| {
            Date::parse_str(text)
                .and_then(|date| ParsedDateTime::from_timestamp(date.timestamp(), 0))
        })
        .map_err(|_error| {
            BodyError::value_error(&["query", name], "Expected a datetime".to_owned())
        })?;
    let nanos = parsed.time.microsecond.checked_mul(1_000).ok_or_else(|| {
        BodyError::value_error(&["query", name], "Datetime out of range".to_owned())
    })?;
    DateTime::from_timestamp(parsed.timestamp_tz(), nanos)
        .ok_or_else(|| BodyError::value_error(&["query", name], "Datetime out of range".to_owned()))
}
