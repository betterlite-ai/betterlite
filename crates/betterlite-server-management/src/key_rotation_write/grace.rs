use betterlite_core::duration::error::DurationError;
use betterlite_core::duration::seconds::duration_in_seconds;
use chrono::{DateTime, TimeDelta, Utc};
use jiff::tz::TimeZoneDatabase;

// "" revokes at once, an unparsable spec is LiteLLM's ValueError warning, a positive one retains the old key
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraceDecision {
    Skip,
    InvalidFormat { spec: String },
    Retain(DateTime<Utc>),
}

pub struct GraceTime<'time> {
    pub now: DateTime<Utc>,
    pub timezone: Option<&'time str>,
    pub database: &'time TimeZoneDatabase,
}
pub fn grace_decision(spec: &str, time: &GraceTime<'_>) -> Result<GraceDecision, DurationError> {
    if spec.is_empty() {
        return Ok(GraceDecision::Skip);
    }
    let seconds = match duration_in_seconds(spec, time.now, time.timezone, time.database) {
        Ok(duration) => duration.seconds,
        Err(DurationError::InvalidFormat { .. } | DurationError::UnsupportedUnit { .. }) => {
            return Ok(GraceDecision::InvalidFormat {
                spec: spec.to_owned(),
            });
        }
        Err(error) => return Err(error),
    };
    if seconds <= 0 {
        return Ok(GraceDecision::Skip);
    }
    let offset = TimeDelta::try_seconds(seconds).ok_or(DurationError::TimestampOutOfRange)?;
    let revoke_at = time
        .now
        .checked_add_signed(offset)
        .ok_or(DurationError::TimestampOutOfRange)?;
    Ok(GraceDecision::Retain(revoke_at))
}
