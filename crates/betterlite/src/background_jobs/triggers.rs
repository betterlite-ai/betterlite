use chrono::{DateTime, TimeDelta, Utc};
use jiff::civil;
use jiff::tz::{AmbiguousOffset, TimeZone};

use crate::scheduled_job_stagger::Trigger;

// APScheduler's cron trigger with an hour, a minute and one IANA timezone: the fallback statistics job's daily slot.
pub(crate) struct LocalTimeCron {
    zone: TimeZone,
    hour: i8,
    minute: i8,
}

impl LocalTimeCron {
    pub(crate) fn daily(zone: &str, hour: i8, minute: i8) -> Result<Self, jiff::Error> {
        let resolved = TimeZone::get(zone)?;
        // DateTime::new checks the hour and minute ranges the way CronTrigger's field validation does.
        civil::DateTime::new(2000, 1, 1, hour, minute, 0, 0)?;
        Ok(Self {
            zone: resolved,
            hour,
            minute,
        })
    }
}

impl Trigger for LocalTimeCron {
    fn next_fire_time(
        &self,
        previous_fire_time: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        let start = match previous_fire_time {
            Some(previous) => {
                let bumped = previous.checked_add_signed(TimeDelta::microseconds(1))?;
                let candidate = now.min(bumped);
                if candidate == previous {
                    bumped
                } else {
                    candidate
                }
            }
            None => now,
        };
        let nanos = start.timestamp_subsec_nanos();
        let rounded = if nanos == 0 {
            start
        } else {
            let rest = 1_000_000_000_u32.checked_sub(nanos)?;
            start.checked_add_signed(TimeDelta::nanoseconds(i64::from(rest)))?
        };
        let instant = timestamp_of(rounded)?;
        let local = self.zone.to_datetime(instant);
        let date = local.date();
        let today = civil::DateTime::new(
            date.year(),
            date.month(),
            date.day(),
            self.hour,
            self.minute,
            0,
            0,
        )
        .ok()?;
        let mut fire = wall_clock_instant(&self.zone, today)?;
        if fire < instant {
            let tomorrow = date.tomorrow().ok()?;
            let next = civil::DateTime::new(
                tomorrow.year(),
                tomorrow.month(),
                tomorrow.day(),
                self.hour,
                self.minute,
                0,
                0,
            )
            .ok()?;
            fire = wall_clock_instant(&self.zone, next)?;
        }
        chrono_time(fire)
    }
}

// ZoneInfo with fold=0: an unambiguous instant, the pre-transition side of a repeated hour or a gap.
fn wall_clock_instant(zone: &TimeZone, civil: civil::DateTime) -> Option<jiff::Timestamp> {
    let ambiguous = zone.to_ambiguous_timestamp(civil);
    let offset = match ambiguous.offset() {
        AmbiguousOffset::Unambiguous { offset } => offset,
        AmbiguousOffset::Gap { before, .. } | AmbiguousOffset::Fold { before, .. } => before,
    };
    offset.to_timestamp(civil).ok()
}

fn timestamp_of(moment: DateTime<Utc>) -> Option<jiff::Timestamp> {
    let nanos = i32::try_from(moment.timestamp_subsec_nanos()).ok()?;
    jiff::Timestamp::new(moment.timestamp(), nanos).ok()
}

fn chrono_time(timestamp: jiff::Timestamp) -> Option<DateTime<Utc>> {
    let nanos = u32::try_from(timestamp.subsec_nanosecond()).ok()?;
    DateTime::from_timestamp(timestamp.as_second(), nanos)
}
