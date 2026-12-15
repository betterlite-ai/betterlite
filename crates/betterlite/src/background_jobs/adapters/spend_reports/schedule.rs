use std::ops::Bound::{Excluded, Included, Unbounded};
use std::ops::RangeBounds as _;
use std::slice;
use std::sync::Arc;
use std::time::Duration;

use betterlite_server::alerting::spend_report_jobs::SpendJobSettings;
use chrono::{DateTime, TimeDelta, Utc};
use tokio::task::coop::consume_budget;
use tokio::task::{JoinSet, yield_now};
use tokio::time::sleep;

use super::{SpendReportsParts, run_report};
use crate::scheduled_job_stagger::timing::log_job_submitted;
use crate::scheduled_job_stagger::{JobSubmission, Trigger};

const WAIT_STEP: Duration = Duration::from_secs(1);

pub(super) struct ReportSchedule {
    pub(super) base: Arc<dyn Trigger>,
    pub(super) period_seconds: Option<u32>,
}

impl ReportSchedule {
    fn last_due(&self, first: DateTime<Utc>, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        if let Some(seconds) = self.period_seconds {
            let period = i64::from(seconds);
            let elapsed = now.signed_duration_since(first).num_seconds();
            let skipped = elapsed.checked_div(period)?.checked_mul(period)?;
            return first.checked_add_signed(TimeDelta::try_seconds(skipped)?);
        }
        // Local calendar months have variable lengths, including daylight saving transitions.
        let mut latest = first;
        while let Some(after) = self.base.next_fire_time(Some(latest), now) {
            if (Excluded(latest), Included(now)).contains(&after) {
                latest = after;
            } else {
                break;
            }
        }
        Some(latest)
    }
}

fn first_fire(
    delay: Option<u64>,
    trigger: &dyn Trigger,
    origin: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    delay.map_or_else(
        || trigger.next_fire_time(None, origin),
        |seconds| {
            let delta = i64::try_from(seconds)
                .ok()
                .and_then(TimeDelta::try_seconds)?;
            origin.checked_add_signed(delta)
        },
    )
}

// The shared dispatcher logs before entering a batch, so stream its occurrences under one tracked task.
struct ReportBatch {
    job: SpendJobSettings,
    first: DateTime<Utc>,
    last: DateTime<Utc>,
}

impl JobSubmission for ReportBatch {
    fn job_id(&self) -> &str {
        self.job.id
    }

    fn scheduled_run_times(&self) -> &[DateTime<Utc>] {
        slice::from_ref(&self.first)
    }
}

impl ReportBatch {
    fn submit(
        self,
        parts: &SpendReportsParts,
        schedule: &ReportSchedule,
        running: &mut JoinSet<()>,
    ) {
        let limit = parts.defaults.max_instances;
        if running.len() == usize::try_from(limit).unwrap_or(usize::MAX) {
            tracing::warn!(
                "Execution of job {} skipped: maximum number of running instances reached ({limit})",
                self.job.id
            );
            return;
        }
        log_job_submitted(&self, &|| parts.clock.now());
        let work = self.run(parts.clone(), Arc::clone(&schedule.base));
        let _handle = running.spawn(parts.tasks.track_future(work));
    }

    async fn run(self, parts: SpendReportsParts, trigger: Arc<dyn Trigger>) {
        let grace = i64::try_from(parts.defaults.misfire_grace_seconds)
            .ok()
            .and_then(TimeDelta::try_seconds);
        let mut scheduled = self.first;
        loop {
            // Yield cooperatively even when every occurrence misses its grace period.
            consume_budget().await;
            let delay = parts.clock.now().signed_duration_since(scheduled);
            if grace.is_some_and(|limit| delay > limit) {
                tracing::warn!("Run time of job {} was missed by {delay}", self.job.id);
            } else {
                tracing::info!("Running job {} (scheduled at {scheduled})", self.job.id);
                run_report(&parts, self.job).await;
            }
            let Some(next) = trigger
                .next_fire_time(Some(scheduled), self.last)
                .filter(|time| (Excluded(scheduled), Included(self.last)).contains(time))
            else {
                break;
            };
            scheduled = next;
        }
    }
}

pub(super) async fn run_spend_job(
    parts: SpendReportsParts,
    job: SpendJobSettings,
    schedule: ReportSchedule,
) {
    let mut running = JoinSet::new();
    let trigger = schedule.base.as_ref();
    let mut next_fire = first_fire(job.first_run_delay_seconds, trigger, parts.clock.now());
    while !parts.tasks.is_closed() {
        while let Some(result) = running.try_join_next() {
            if result.is_err() {
                tracing::error!(job_id = job.id, "scheduled job panicked");
            } else {
                tracing::debug!(job_id = job.id, "scheduled job finished");
            }
        }
        let Some(next) = next_fire else {
            break;
        };
        let now = parts.clock.now();
        let remaining = next.signed_duration_since(now);
        if remaining > TimeDelta::zero() {
            sleep(remaining.to_std().unwrap_or(WAIT_STEP).min(WAIT_STEP)).await;
            continue;
        }
        let Some(last) = schedule.last_due(next, now) else {
            break;
        };
        let first = if parts.defaults.coalesce { last } else { next };
        ReportBatch { job, first, last }.submit(&parts, &schedule, &mut running);
        next_fire = trigger
            .next_fire_time(Some(last), now)
            .filter(|after| (Excluded(last), Unbounded).contains(after));
        yield_now().await;
    }
    // Drain every submitted instance before releasing the scheduling task.
    while let Some(result) = running.join_next().await {
        if let Err(error) = result {
            tracing::error!(job_id = job.id, %error, "spend report failed during shutdown");
        }
    }
}
