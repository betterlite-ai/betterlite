use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Included};
use std::ops::RangeBounds as _;
use std::sync::Arc;
use std::time::Duration;

use betterlite_server::alerting::spend_report_jobs::SpendJobSettings;
use chrono::{DateTime, TimeDelta, Utc};
use tokio::task::{JoinSet, yield_now};
use tokio::time::sleep;

use super::{SpendReportsParts, run_report};
use crate::job_scheduler::runner::{Inner, JobRecord};
use crate::job_scheduler::{JobFn, SchedulerState};
use crate::scheduled_job_stagger::{NextRunTime, Trigger};

const WAIT_STEP: Duration = Duration::from_secs(1);

// The shared dispatcher caps each due list at 10,000. Jump to the last due fire before that cap can split a coalesced batch.
pub(super) struct CoalescingTrigger {
    pub(super) base: Box<dyn Trigger>,
    pub(super) period_seconds: Option<u32>,
}

impl Trigger for CoalescingTrigger {
    fn next_fire_time(
        &self,
        previous_fire_time: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        let mut next = self.base.next_fire_time(previous_fire_time, now)?;
        if let Some(seconds) = self.period_seconds {
            let period = i64::from(seconds);
            let elapsed = now.signed_duration_since(next).num_seconds().max(0);
            let skipped = elapsed.checked_div(period)?.checked_mul(period)?;
            return next.checked_add_signed(TimeDelta::try_seconds(skipped)?);
        }
        // Local calendar months have variable lengths, including daylight saving transitions.
        while let Some(after) = self.base.next_fire_time(Some(next), now) {
            if (Excluded(next), Included(now)).contains(&after) {
                next = after;
            } else {
                break;
            }
        }
        Some(next)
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

fn report_runner(
    parts: &SpendReportsParts,
    job: SpendJobSettings,
    trigger: Box<dyn Trigger>,
) -> Inner {
    let next_fire = first_fire(
        job.first_run_delay_seconds,
        trigger.as_ref(),
        parts.clock.now(),
    );
    let batch = parts.clone();
    let run: JobFn = Arc::new(move || {
        let report = batch.clone();
        Box::pin(batch.tasks.track_future(async move {
            run_report(&report, job).await;
        }))
    });
    let record = JobRecord {
        trigger: Arc::from(trigger),
        run,
        origin: NextRunTime::Explicit(next_fire),
        next_fire,
        period_seconds: None,
        misfire_grace_seconds: None,
        max_instances: None,
    };
    Inner {
        state: SchedulerState::Running,
        jobs: BTreeMap::from([(job.id.to_owned(), record)]),
        tasks: JoinSet::new(),
        task_runs: BTreeMap::new(),
        runs: BTreeMap::new(),
        next_run_id: 0,
        listeners: Vec::new(),
    }
}

pub(super) async fn run_spend_job(
    parts: SpendReportsParts,
    job: SpendJobSettings,
    trigger: Box<dyn Trigger>,
) {
    let mut runner = report_runner(&parts, job, trigger);
    while !parts.tasks.is_closed() {
        runner.reap();
        let Some(next) = runner.jobs.get(job.id).and_then(|record| record.next_fire) else {
            break;
        };
        let remaining = next.signed_duration_since(parts.clock.now());
        if remaining > TimeDelta::zero() {
            sleep(remaining.to_std().unwrap_or(WAIT_STEP).min(WAIT_STEP)).await;
        } else {
            runner.dispatch_due(&parts.clock, parts.defaults);
            yield_now().await;
        }
    }
    // ProxyScheduler::shutdown aborts its JoinSet. The tracker must drain reports already being sent.
    while let Some(result) = runner.tasks.join_next().await {
        if let Err(error) = result {
            tracing::error!(job_id = job.id, %error, "spend report failed during shutdown");
        }
    }
}
