use chrono::{DateTime, TimeDelta, Utc};
use jiff::Timestamp;
use jiff::civil::{Date, DateTime as CivilDateTime};
use jiff::tz::{AmbiguousOffset, TimeZone, TimeZoneDatabase};

use crate::scheduled_job_stagger::Trigger;

// APScheduler's cron trigger with an hour, a minute and one IANA timezone: the fallback statistics job's daily slot.
pub(crate) struct LocalTimeCron {
    zone: TimeZone,
    hour: i8,
    minute: i8,
}

impl LocalTimeCron {
    pub(crate) fn daily(
        database: &TimeZoneDatabase,
        zone: &str,
        hour: i8,
        minute: i8,
    ) -> Result<Self, jiff::Error> {
        let resolved = database.get(zone)?;
        // DateTime::new checks the hour and minute ranges the way CronTrigger's field validation does.
        let slot = CivilDateTime::new(2000, 1, 1, hour, minute, 0, 0)?;
        Ok(Self {
            zone: resolved,
            hour: slot.hour(),
            minute: slot.minute(),
        })
    }

    // The zone's next wall-clock hour:minute slot: today when it is still ahead, tomorrow otherwise.
    fn next_slot(&self, instant: Timestamp) -> Option<Timestamp> {
        let local = self.zone.to_datetime(instant);
        let date = local.date();
        let fire = wall_clock_instant(&self.zone, self.slot_on(date)?)?;
        if fire >= instant {
            return Some(fire);
        }
        wall_clock_instant(&self.zone, self.slot_on(date.tomorrow().ok()?)?)
    }

    fn slot_on(&self, date: Date) -> Option<CivilDateTime> {
        CivilDateTime::new(
            date.year(),
            date.month(),
            date.day(),
            self.hour,
            self.minute,
            0,
            0,
        )
        .ok()
    }
}

impl Trigger for LocalTimeCron {
    fn next_fire_time(
        &self,
        previous_fire_time: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        let start = start_after(previous_fire_time, now)?;
        let instant = Timestamp::from_second(round_up_to_second(start)?.timestamp()).ok()?;
        let fire = self.next_slot(instant)?;
        let fire_nanos = u32::try_from(fire.subsec_nanosecond()).ok()?;
        DateTime::from_timestamp(fire.as_second(), fire_nanos)
    }
}

// APScheduler moves a recomputed fire time one microsecond past the previous one, and never into the past.
fn start_after(previous: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let Some(last) = previous else {
        return Some(now);
    };
    let bumped = last.checked_add_signed(TimeDelta::microseconds(1))?;
    let candidate = now.min(bumped);
    Some(if candidate == last { bumped } else { candidate })
}

// APScheduler fires on whole seconds, so a start carrying a fraction rounds up to the next second.
fn round_up_to_second(start: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let nanos = start.timestamp_subsec_nanos();
    if nanos == 0 {
        return Some(start);
    }
    let rest = 1_000_000_000_u32.checked_sub(nanos)?;
    start.checked_add_signed(TimeDelta::nanoseconds(i64::from(rest)))
}

// ZoneInfo with fold=0: an unambiguous instant, the pre-transition side of a repeated hour or a gap.
fn wall_clock_instant(zone: &TimeZone, local: CivilDateTime) -> Option<Timestamp> {
    let ambiguous = zone.to_ambiguous_timestamp(local);
    let offset = match ambiguous.offset() {
        AmbiguousOffset::Unambiguous { offset } => offset,
        AmbiguousOffset::Gap { before, .. } | AmbiguousOffset::Fold { before, .. } => before,
    };
    offset.to_timestamp(local).ok()
}
