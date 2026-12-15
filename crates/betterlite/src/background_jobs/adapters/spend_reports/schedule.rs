use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use betterlite_server::alerting::spend_report_jobs::SpendJobSettings;
use chrono::{DateTime, TimeDelta, Utc};
use tokio::task::yield_now;
use tokio::time::{Instant, sleep};
use tokio_util::task::TaskTracker;

use super::SpendReportsParts;
use super::run_report;
use crate::scheduled_job_stagger::Trigger;

const WAIT_STEP: Duration = Duration::from_secs(1);
const MAX_DUE_RUNS: usize = 10_000;

#[derive(Clone, Copy)]
struct ScheduleClock {
    started: Instant,
    origin: DateTime<Utc>,
}

impl ScheduleClock {
    fn now(&self) -> DateTime<Utc> {
        let delta = match TimeDelta::from_std(self.started.elapsed()) {
            Ok(elapsed) => elapsed,
            Err(_out_of_range) => TimeDelta::zero(),
        };
        self.origin.checked_add_signed(delta).unwrap_or(self.origin)
    }

    fn deadline(&self, scheduled: DateTime<Utc>) -> Instant {
        let delta = scheduled
            .signed_duration_since(self.origin)
            .to_std()
            .unwrap_or(Duration::ZERO);
        self.started.checked_add(delta).unwrap_or(self.started)
    }
}

struct DueWindow {
    run_times: Vec<DateTime<Utc>>,
    next: Option<DateTime<Utc>>,
}

fn first_fire(
    delay: Option<u64>,
    trigger: &dyn Trigger,
    origin: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    match delay {
        Some(seconds) => {
            let delta = i64::try_from(seconds)
                .ok()
                .and_then(TimeDelta::try_seconds)
                .unwrap_or(TimeDelta::zero());
            Some(origin.checked_add_signed(delta).unwrap_or(origin))
        }
        None => trigger.next_fire_time(None, origin),
    }
}

fn due_window(
    trigger: &dyn Trigger,
    first: DateTime<Utc>,
    now: DateTime<Utc>,
    coalesce: bool,
) -> Option<DueWindow> {
    let mut run_times = Vec::new();
    let mut current = first;
    let mut next = None;
    while current <= now {
        if run_times.len() >= MAX_DUE_RUNS {
            tracing::warn!(
                "scheduled job reached the {MAX_DUE_RUNS} due-run cap; dropping the rest"
            );
            next = Some(current);
            break;
        }
        run_times.push(current);
        let Some(after) = trigger.next_fire_time(Some(current), now) else {
            next = None;
            break;
        };
        if after <= current {
            tracing::warn!(next = %after, "the scheduled trigger did not advance; stopping its due runs");
            next = None;
            break;
        }
        current = after;
        next = Some(current);
    }
    if run_times.is_empty() {
        return None;
    }
    if coalesce {
        let latest = run_times.pop()?;
        run_times.clear();
        run_times.push(latest);
    }
    Some(DueWindow { run_times, next })
}

pub(super) async fn run_spend_job(
    parts: SpendReportsParts,
    job: SpendJobSettings,
    trigger: Box<dyn Trigger>,
) {
    let schedule = ScheduleClock {
        started: Instant::now(),
        origin: parts.clock.now(),
    };
    let active = Arc::new(AtomicU32::new(0));
    let Some(mut scheduled) = first_fire(
        job.first_run_delay_seconds,
        trigger.as_ref(),
        schedule.origin,
    ) else {
        return;
    };
    loop {
        if !wait_until(&parts.tasks, schedule.deadline(scheduled)).await {
            return;
        }
        let Some(window) = due_window(
            trigger.as_ref(),
            scheduled,
            schedule.now(),
            parts.defaults.coalesce,
        ) else {
            return;
        };
        let DueWindow { run_times, next } = window;
        dispatch_due(&parts, job, run_times, &schedule, &active);
        let Some(next) = next else {
            return;
        };
        scheduled = next;
        yield_now().await;
    }
}

fn dispatch_due(
    parts: &SpendReportsParts,
    job: SpendJobSettings,
    run_times: Vec<DateTime<Utc>>,
    schedule: &ScheduleClock,
    active: &Arc<AtomicU32>,
) {
    if active.load(Ordering::SeqCst) >= parts.defaults.max_instances {
        tracing::warn!(
            "Execution of job {} skipped: maximum number of running instances reached ({})",
            job.id,
            parts.defaults.max_instances
        );
        return;
    }
    let _previous = active.fetch_add(1, Ordering::SeqCst);
    let batch = parts.clone();
    let clock = *schedule;
    let counter = Arc::clone(active);
    let _handle = parts.tasks.spawn(async move {
        run_due(&batch, job, &run_times, &clock).await;
        let _previous = counter.fetch_sub(1, Ordering::SeqCst);
    });
}

async fn run_due(
    parts: &SpendReportsParts,
    job: SpendJobSettings,
    run_times: &[DateTime<Utc>],
    schedule: &ScheduleClock,
) {
    let grace = i64::try_from(parts.defaults.misfire_grace_seconds)
        .ok()
        .and_then(TimeDelta::try_seconds);
    for run_time in run_times {
        let overdue = schedule.now().signed_duration_since(*run_time);
        let missed = matches!(grace, Some(limit) if overdue > limit);
        if missed {
            tracing::warn!("Run time of job {} was missed by {overdue}", job.id);
            continue;
        }
        tracing::info!("Running job {} (scheduled at {run_time})", job.id);
        run_report(parts, job).await;
    }
}

async fn wait_until(tasks: &TaskTracker, deadline: Instant) -> bool {
    loop {
        if tasks.is_closed() {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        let remaining = deadline.saturating_duration_since(now);
        sleep(remaining.min(WAIT_STEP)).await;
    }
}
