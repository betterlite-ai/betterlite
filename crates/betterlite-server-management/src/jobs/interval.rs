use std::future::Future;
use std::pin::pin;
use std::time::Duration;

use futures_util::future::{Either, select};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior, interval_at};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

mod tests;

// The words proxy_server's registration block logs for one interval job.
pub struct JobNames {
    // the debug line names the str_to_bool result, such as key_rotation_enabled
    pub flag: &'static str,
    pub title: &'static str,
    pub label: &'static str,
    pub variable: &'static str,
}

pub struct ScheduledJob {
    pub names: &'static JobNames,
    pub enabled: bool,
    pub interval_seconds: i64,
    pub has_database: bool,
}

pub enum Registration {
    Disabled,
    MissingDatabase,
    Failed(SetupError),
    Ready,
}

#[derive(Debug, thiserror::Error)]
pub enum SetupError {
    #[error("the job needs a positive interval in seconds, got {seconds}")]
    Interval { seconds: i64 },
}

// The str_to_bool result is logged, then only true with a database schedules the job; a bad interval logs the setup failure.
pub fn register(job: &ScheduledJob) -> Registration {
    let names = job.names;
    tracing::debug!("{}: {}", names.flag, job.enabled);
    if !job.enabled {
        tracing::debug!(
            "{} disabled (set {}=true to enable)",
            names.title,
            names.variable
        );
        return Registration::Disabled;
    }
    if !job.has_database {
        tracing::warn!("{} enabled but prisma_client not available", names.title);
        return Registration::MissingDatabase;
    }
    if job.interval_seconds <= 0 {
        let error = SetupError::Interval {
            seconds: job.interval_seconds,
        };
        tracing::warn!("Failed to setup {} job: {error}", names.label);
        return Registration::Failed(error);
    }
    tracing::debug!(
        "{} background job scheduled every {} seconds ({}=true)",
        names.title,
        job.interval_seconds,
        names.variable
    );
    Registration::Ready
}

// APScheduler's interval job waits one period before its first run; a missed period runs once, not once per period
pub fn spawn_interval_job<F, Fut>(
    job: F,
    interval_seconds: i64,
    tasks: &TaskTracker,
    shutdown: &CancellationToken,
) -> Option<JoinHandle<()>>
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let seconds = u64::try_from(interval_seconds)
        .ok()
        .filter(|seconds| *seconds > 0)?;
    let period = Duration::from_secs(seconds);
    let start = Instant::now().checked_add(period)?;
    let stopping = shutdown.clone();
    Some(tasks.spawn(async move {
        let mut ticker = interval_at(start, period);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        while let Either::Left(_) = select(pin!(ticker.tick()), pin!(stopping.cancelled())).await {
            job().await;
        }
    }))
}
