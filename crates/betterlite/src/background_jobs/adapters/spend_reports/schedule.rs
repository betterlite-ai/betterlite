use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Included, Unbounded};
use std::ops::RangeBounds as _;
use std::sync::Arc;
use std::time::Duration;

use betterlite_server::alerting::spend_report_jobs::SpendJobSettings;
use chrono::{DateTime, TimeDelta, Utc};
use tokio::task::coop::consume_budget;
use tokio::task::{JoinSet, yield_now};
use tokio::time::sleep;

use super::{SpendReportsParts, run_report};
use crate::job_scheduler::runner::{Inner, JobRecord};
use crate::job_scheduler::{JobFn, SchedulerState};
use crate::scheduled_job_stagger::timing::log_job_submitted;
use crate::scheduled_job_stagger::{NextRunTime, Trigger};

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

// Submit one instance per wakeup. The dispatcher's 10,000-entry cap must never
// split a single backlog into competing instances.
#[derive(Clone, Copy)]
struct ReportBatch {
    first: DateTime<Utc>,
    last: DateTime<Utc>,
}

impl Trigger for ReportBatch {
    fn next_fire_time(
        &self,
        previous_fire_time: Option<DateTime<Utc>>,
        _now: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        previous_fire_time.is_none().then_some(self.first)
    }
}

async fn run_batch(
    parts: &SpendReportsParts,
    job: SpendJobSettings,
    trigger: &dyn Trigger,
    batch: ReportBatch,
) {
    // The dispatcher already checked grace for a single occurrence.
    if batch.first == batch.last {
        run_report(parts, job).await;
        return;
    }
    // Recheck grace after each send. Consume Tokio's cooperative budget even
    // when an entire chunk of overdue occurrences misses its grace period.
    let grace = i64::try_from(parts.defaults.misfire_grace_seconds)
        .ok()
        .and_then(TimeDelta::try_seconds);
    let mut scheduled = batch.first;
    loop {
        consume_budget().await;
        let delay = parts.clock.now().signed_duration_since(scheduled);
        if grace.is_some_and(|limit| delay > limit) {
            tracing::warn!("Run time of job {} was missed by {delay}", job.id);
        } else {
            run_report(parts, job).await;
        }
        let Some(next) = trigger
            .next_fire_time(Some(scheduled), batch.last)
            .filter(|time| (Excluded(scheduled), Included(batch.last)).contains(time))
        else {
            break;
        };
        scheduled = next;
    }
}

fn report_record(
    parts: &SpendReportsParts,
    job: SpendJobSettings,
    base: Arc<dyn Trigger>,
    batch: ReportBatch,
) -> JobRecord {
    let report = parts.clone();
    let run: JobFn = Arc::new(move || {
        let inputs = report.clone();
        let trigger = Arc::clone(&base);
        Box::pin(report.tasks.track_future(async move {
            run_batch(&inputs, job, trigger.as_ref(), batch).await;
        }))
    });
    let next_fire = batch.next_fire_time(None, parts.clock.now());
    JobRecord {
        trigger: Arc::new(batch),
        run,
        origin: NextRunTime::Explicit(next_fire),
        next_fire,
        period_seconds: None,
        // A stale first occurrence cannot disqualify the rest of the batch.
        misfire_grace_seconds: (batch.first != batch.last).then_some(u64::MAX),
        max_instances: None,
    }
}

pub(super) async fn run_spend_job(
    parts: SpendReportsParts,
    job: SpendJobSettings,
    schedule: ReportSchedule,
) {
    let clock = Arc::clone(&parts.clock);
    let mut runner = Inner {
        state: SchedulerState::Running,
        jobs: BTreeMap::new(),
        tasks: JoinSet::new(),
        task_runs: BTreeMap::new(),
        runs: BTreeMap::new(),
        next_run_id: 0,
        listeners: vec![Box::new(move |event| {
            log_job_submitted(event, &|| clock.now());
        })],
    };
    let mut next_fire = first_fire(
        job.first_run_delay_seconds,
        schedule.base.as_ref(),
        parts.clock.now(),
    );
    while !parts.tasks.is_closed() {
        runner.reap();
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
        let batch = ReportBatch { first, last };
        let record = report_record(&parts, job, Arc::clone(&schedule.base), batch);
        let _previous = runner.jobs.insert(job.id.to_owned(), record);
        runner.dispatch_due(&parts.clock, parts.defaults);
        // A backwards correction between wakeup and dispatch can leave the
        // one-shot record pending. Retry from the same first occurrence.
        if runner.jobs.is_empty() {
            next_fire = schedule
                .base
                .next_fire_time(Some(last), now)
                .filter(|after| (Excluded(last), Unbounded).contains(after));
        }
        yield_now().await;
    }
    // ProxyScheduler::shutdown aborts its JoinSet. The tracker must drain reports already being sent.
    while let Some(result) = runner.tasks.join_next().await {
        if let Err(error) = result {
            tracing::error!(job_id = job.id, %error, "spend report failed during shutdown");
        }
    }
}
