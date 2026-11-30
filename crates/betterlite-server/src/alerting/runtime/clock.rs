use std::time::Duration;

use betterlite_logging::alert_digest::Clock as DigestClock;
use betterlite_logging::hanging_requests::clock::Clock as EpochClock;
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};

// the hanging cache counts epoch seconds; DigestBuckets wants a wall clock, from the same source
pub(crate) struct EpochDigestClock {
    pub(crate) epoch: EpochClock,
}

impl DigestClock for EpochDigestClock {
    fn now(&self) -> DateTime<FixedOffset> {
        let seconds = (self.epoch)();
        let Ok(duration) = Duration::try_from_secs_f64(seconds.max(0.0_f64)) else {
            return DateTime::<Utc>::UNIX_EPOCH.fixed_offset();
        };
        let Ok(delta) = TimeDelta::from_std(duration) else {
            return DateTime::<Utc>::UNIX_EPOCH.fixed_offset();
        };
        DateTime::<Utc>::UNIX_EPOCH
            .checked_add_signed(delta)
            .map_or_else(
                || DateTime::<Utc>::UNIX_EPOCH.fixed_offset(),
                |instant| instant.fixed_offset(),
            )
    }
}
