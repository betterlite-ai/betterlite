use std::future::Future;
use std::pin::pin;
use std::time::Duration;

use betterlite_config::sections::key_rotation::Settings;
use futures_util::future::{Either, select};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior, interval_at};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

// proxy_server's KEY ROTATION block: the str_to_bool result is logged, then only true schedules the job
pub enum Registration {
    Disabled,
    MissingDatabase,
    Failed(SetupError),
    Ready,
}

#[derive(Debug, thiserror::Error)]
pub enum SetupError {
    #[error("key rotation needs a positive check interval, got {seconds}")]
    Interval { seconds: i64 },
}

// the scheduler id APScheduler registers, distinct from the lock id litellm_key_rotation_job
pub const SCHEDULER_ID: &str = "key_rotation_job";

pub fn register(settings: &Settings, has_database: bool) -> Registration {
    tracing::debug!(enabled = settings.enabled, "key_rotation_enabled");
    if !settings.enabled {
        tracing::debug!("Key rotation disabled (set LITELLM_KEY_ROTATION_ENABLED=true to enable)");
        return Registration::Disabled;
    }
    if !has_database {
        tracing::warn!("Key rotation enabled but prisma_client not available");
        return Registration::MissingDatabase;
    }
    if settings.check_interval_seconds <= 0 {
        let error = SetupError::Interval {
            seconds: settings.check_interval_seconds,
        };
        tracing::warn!("Failed to setup key rotation job: {error}");
        return Registration::Failed(error);
    }
    tracing::debug!(
        "Key rotation background job scheduled every {} seconds (LITELLM_KEY_ROTATION_ENABLED=true)",
        settings.check_interval_seconds
    );
    Registration::Ready
}

// APScheduler's interval job waits one period before its first run; a missed period runs once, not once per period
pub fn spawn_rotation<F, Fut>(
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
        loop {
            match select(pin!(ticker.tick()), pin!(stopping.cancelled())).await {
                Either::Left(_) => job().await,
                Either::Right(_) => break,
            }
        }
    }))
}
