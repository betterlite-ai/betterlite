use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::scheduled_job_stagger::Settings as StaggerSettings;
use betterlite_server::alerting::spend_report_jobs::{
    SpendJobRunner, SpendJobSchedule, SpendJobSettings, SpendJobTarget, SpendPodLock,
};
use tokio_util::task::TaskTracker;

use self::schedule::{CoalescingTrigger, run_spend_job};
use super::super::ports::{SpendLockManager, SpendReportSpawner};
use crate::job_scheduler::Clock;
use crate::job_scheduler::env::JobDefaults;
use crate::job_scheduler::triggers::{CronTrigger, CronZone, IntervalTrigger};
use crate::scheduled_job_stagger::Trigger;
use crate::scheduled_job_stagger::apply::stagger_trigger;

mod schedule;

const SECONDS_IN_A_DAY: u64 = 86_400;

#[derive(Clone)]
pub struct SpendReportsParts {
    pub tasks: TaskTracker,
    pub lock: Arc<dyn SpendLockManager>,
    pub target: Arc<dyn SpendJobTarget>,
    pub has_database: bool,
    pub clock: Arc<dyn Clock>,
    pub stagger: StaggerSettings,
    pub identity: String,
    pub defaults: JobDefaults,
}

pub struct SpendReports {
    parts: SpendReportsParts,
}

impl SpendReports {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B10299 builds this port through its fixed constructor
    pub const fn new(parts: SpendReportsParts) -> Self {
        Self { parts }
    }
}

impl SpendReportSpawner for SpendReports {
    fn spawn(&self, job: SpendJobSettings) {
        let parts = self.parts.clone();
        let _handle = self.parts.tasks.spawn(async move {
            let Some(trigger) = job_trigger(&parts, job) else {
                return;
            };
            run_spend_job(parts, job, trigger).await;
        });
    }
}

fn job_trigger(parts: &SpendReportsParts, job: SpendJobSettings) -> Option<Box<dyn Trigger>> {
    let (base, period_seconds): (Box<dyn Trigger>, Option<u32>) = match job.schedule {
        SpendJobSchedule::EveryDays(days) => {
            let seconds = u64::from(days).saturating_mul(SECONDS_IN_A_DAY);
            let interval: Box<dyn Trigger> = Box::new(IntervalTrigger { seconds });
            (interval, u32::try_from(seconds.max(1)).ok())
        }
        SpendJobSchedule::EverySeconds(seconds) => (
            Box::new(IntervalTrigger {
                seconds: u64::from(seconds),
            }),
            Some(seconds.max(1)),
        ),
        SpendJobSchedule::MonthlyOnFirstDay => {
            let trigger = match CronTrigger::from_crontab("0 0 1 * *", CronZone::Local) {
                Ok(parsed) => parsed,
                Err(error) => {
                    tracing::error!("the monthly spend report crontab is invalid: {error}");
                    return None;
                }
            };
            (Box::new(trigger), None)
        }
    };
    let stagger = &parts.stagger;
    let identity = &parts.identity;
    let trigger = if stagger.enabled {
        stagger_trigger(job.id, base, period_seconds, stagger, identity)
    } else {
        base
    };
    if parts.defaults.coalesce {
        Some(Box::new(CoalescingTrigger {
            base: trigger,
            period_seconds,
        }))
    } else {
        Some(trigger)
    }
}

struct LockAdapter(Arc<dyn SpendLockManager>);

#[async_trait]
impl SpendPodLock for LockAdapter {
    async fn acquire_lock(&self, job_id: &str, ttl_seconds: u64) -> Option<bool> {
        let ttl = i64::try_from(ttl_seconds).unwrap_or(i64::MAX);
        SpendLockManager::acquire_lock(self.0.as_ref(), job_id, Some(ttl), false).await
    }
}

struct TargetAdapter(Arc<dyn SpendJobTarget>);

#[async_trait]
impl SpendJobTarget for TargetAdapter {
    async fn weekly_spend_report(&self, time_range: &str) {
        self.0.weekly_spend_report(time_range).await;
    }

    async fn monthly_spend_report(&self) {
        self.0.monthly_spend_report().await;
    }

    async fn user_spend_alerts(&self, has_database: bool) {
        self.0.user_spend_alerts(has_database).await;
    }
}

async fn run_report(parts: &SpendReportsParts, job: SpendJobSettings) {
    let runner = SpendJobRunner {
        lock: LockAdapter(Arc::clone(&parts.lock)),
        target: TargetAdapter(Arc::clone(&parts.target)),
        has_database: parts.has_database,
    };
    match job.schedule {
        SpendJobSchedule::EveryDays(days) => {
            let range = format!("{days}d");
            runner.run_weekly(&job, &range).await;
        }
        SpendJobSchedule::EverySeconds(_seconds) => runner.run_user_spend(&job).await,
        SpendJobSchedule::MonthlyOnFirstDay => runner.run_monthly(&job).await,
    }
}
