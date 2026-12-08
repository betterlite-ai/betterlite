use chrono::{DateTime, FixedOffset, Utc};

use betterlite_server_guardrails::failure_hook::ports::Clock;

use super::FixtureError;
use super::journal::Journal;

pub const START_INSTANT: &str = "2024-01-01T00:00:00+00:00";
pub const END_INSTANT: &str = "2024-01-01T00:00:02+00:00";

// Each wrapper run samples twice, start then end, so even samples are starts and odd ones ends
pub struct ScriptedClock {
    pub samples: Journal<DateTime<FixedOffset>>,
    pub start: DateTime<FixedOffset>,
    pub end: DateTime<FixedOffset>,
}

impl ScriptedClock {
    pub fn new() -> Result<Self, FixtureError> {
        Ok(Self {
            samples: Journal::default(),
            start: DateTime::parse_from_rfc3339(START_INSTANT)?,
            end: DateTime::parse_from_rfc3339(END_INSTANT)?,
        })
    }
}

impl Clock for ScriptedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        let instant = match self.samples.entries().len() {
            0 | 2 | 4 | 6 => self.start,
            _ => self.end,
        };
        self.samples.record(instant);
        instant
    }
}

pub fn start_instant() -> Result<DateTime<Utc>, FixtureError> {
    Ok(DateTime::parse_from_rfc3339(START_INSTANT)?.with_timezone(&Utc))
}

pub fn end_instant() -> Result<DateTime<Utc>, FixtureError> {
    Ok(DateTime::parse_from_rfc3339(END_INSTANT)?.with_timezone(&Utc))
}
