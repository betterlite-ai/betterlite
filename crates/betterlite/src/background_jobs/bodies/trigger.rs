use betterlite_server_spend::finops::focus::export_schedule::ScheduleTrigger;

use crate::job_scheduler::triggers::{CronTrigger, CronZone, IntervalTrigger};
use crate::scheduled_job_stagger::Trigger;

pub(super) fn interval_trigger(seconds: i64) -> Option<Box<dyn Trigger>> {
    let Ok(interval) = u64::try_from(seconds) else {
        tracing::error!(
            seconds,
            "the export interval does not fit a scheduler interval"
        );
        return None;
    };
    Some(Box::new(IntervalTrigger { seconds: interval }))
}

pub(super) fn schedule_trigger(trigger: ScheduleTrigger) -> Option<Box<dyn Trigger>> {
    match trigger {
        ScheduleTrigger::Interval { seconds } => interval_trigger(seconds),
        ScheduleTrigger::Cron {
            hour,
            minute,
            second,
        } => {
            if second != 0 {
                tracing::error!(
                    second,
                    "the export cron trigger only supports a zero second field"
                );
                return None;
            }
            let expression = match hour {
                Some(hour) => format!("{minute} {hour} * * *"),
                None => format!("{minute} * * * *"),
            };
            match CronTrigger::from_crontab(&expression, CronZone::Utc) {
                Ok(trigger) => Some(Box::new(trigger)),
                Err(error) => {
                    tracing::error!(%error, "the export cron trigger could not be built");
                    None
                }
            }
        }
    }
}
