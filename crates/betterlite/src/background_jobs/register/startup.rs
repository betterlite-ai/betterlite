use std::sync::Arc;

use betterlite_db::gateway_request_tracking::gateway_request_redis::GATEWAY_REQUESTS_JOB_NAME;
use betterlite_db::worker_heartbeat::HEARTBEAT_INTERVAL_SECONDS;
use rand::Rng;
use rand::RngExt as _;
use rust_decimal::prelude::ToPrimitive as _;

use crate::background_jobs::error::BackgroundJobError;
use crate::background_jobs::inputs::BackgroundJobInputs;
use crate::background_jobs::ports::BackgroundScheduler;
use crate::background_jobs::{
    PROXY_WORKER_HEARTBEAT_JOB_ID, RESET_BUDGET_JOB_ID, UPDATE_DAILY_TAG_SPEND_JOB_ID,
    UPDATE_SPEND_JOB_ID,
};
use crate::job_scheduler::triggers::IntervalTrigger;
use crate::job_scheduler::{BoxFuture, JobFn, JobSpec};
use crate::scheduled_job_stagger::NextRunTime;

use super::{interval_seconds, setting_flag, setting_integer};

const BUDGET_OFFSET_MAX: i64 = 30;
const BATCH_OFFSET_MAX: i64 = 5;
const DEFAULT_BUDGET_MIN_SECONDS: i64 = 597;
const DEFAULT_BUDGET_MAX_SECONDS: i64 = 605;
const DEFAULT_BATCH_WRITE_SECONDS: i64 = 10;
const DAILY_TAG_MULTIPLIER: f64 = 2.3;

pub(super) async fn register<R>(
    scheduler: &mut dyn BackgroundScheduler,
    inputs: &BackgroundJobInputs,
    rng: &mut R,
) -> Result<(), BackgroundJobError>
where
    R: Rng + Send + ?Sized,
{
    let budget_interval = budget_interval(inputs, rng)?;
    let batch_interval = batch_interval(inputs, rng)?;
    let misfire = Some(inputs.defaults.misfire_grace_seconds);

    inputs.heartbeat.beat().await;
    let heartbeat = Arc::clone(&inputs.heartbeat);
    let beat: JobFn = Arc::new(move || -> BoxFuture<'static, ()> {
        let tick_heartbeat = Arc::clone(&heartbeat);
        Box::pin(async move { tick_heartbeat.beat().await })
    });
    scheduler.insert_job(JobSpec {
        id: PROXY_WORKER_HEARTBEAT_JOB_ID.to_owned(),
        trigger: Box::new(IntervalTrigger {
            seconds: u64::from(HEARTBEAT_INTERVAL_SECONDS),
        }),
        run: beat,
        replace_existing: true,
        next_run_time: NextRunTime::Unset,
        misfire_grace_seconds: misfire,
        max_instances: None,
    })?;

    if !setting_flag(&inputs.general_settings, "disable_reset_budget")? {
        let factory = Arc::clone(&inputs.handles.budget_reset);
        let run = factory(Arc::clone(&inputs.spend_lock));
        scheduler.insert_job(JobSpec {
            id: RESET_BUDGET_JOB_ID.to_owned(),
            trigger: Box::new(IntervalTrigger {
                seconds: budget_interval,
            }),
            run,
            replace_existing: true,
            next_run_time: NextRunTime::Unset,
            misfire_grace_seconds: misfire,
            max_instances: None,
        })?;
    }

    scheduler.insert_job(JobSpec {
        id: UPDATE_SPEND_JOB_ID.to_owned(),
        trigger: Box::new(IntervalTrigger {
            seconds: batch_interval,
        }),
        run: Arc::clone(&inputs.handles.update_spend),
        replace_existing: true,
        next_run_time: NextRunTime::Unset,
        misfire_grace_seconds: misfire,
        max_instances: None,
    })?;

    // int(batch_writing_interval * DAILY_TAG_SPEND_BATCH_MULTIPLIER): mul_add rounds the product once, like Python's float multiply.
    let batch_float = batch_interval
        .to_f64()
        .ok_or_else(|| BackgroundJobError::OutOfRange {
            name: "proxy_batch_write_at".to_owned(),
        })?;
    let scaled = batch_float.mul_add(DAILY_TAG_MULTIPLIER, 0.0);
    let tag_interval = scaled
        .trunc()
        .to_u64()
        .ok_or_else(|| BackgroundJobError::OutOfRange {
            name: "DAILY_TAG_SPEND_BATCH_MULTIPLIER".to_owned(),
        })?;
    scheduler.insert_job(JobSpec {
        id: UPDATE_DAILY_TAG_SPEND_JOB_ID.to_owned(),
        trigger: Box::new(IntervalTrigger {
            seconds: tag_interval,
        }),
        run: Arc::clone(&inputs.handles.update_daily_tag_spend),
        replace_existing: true,
        next_run_time: NextRunTime::Unset,
        misfire_grace_seconds: misfire,
        max_instances: None,
    })?;
    let tag_float = tag_interval
        .to_f64()
        .ok_or_else(|| BackgroundJobError::OutOfRange {
            name: "DAILY_TAG_SPEND_BATCH_MULTIPLIER".to_owned(),
        })?;
    let ratio = tag_float.mul_add(batch_float.max(1.0).recip(), 0.0);
    tracing::info!(
        "Tag spend update job scheduled at {tag_interval}s interval ({ratio:.1f}x main job interval)"
    );

    let flush = Arc::clone(&inputs.gateway_flush);
    let accumulator = Arc::clone(&inputs.gateway_requests);
    let gateway: JobFn = Arc::new(move || -> BoxFuture<'static, ()> {
        let tick_accumulator = Arc::clone(&accumulator);
        flush(tick_accumulator)
    });
    scheduler.insert_job(JobSpec {
        id: GATEWAY_REQUESTS_JOB_NAME.to_owned(),
        trigger: Box::new(IntervalTrigger {
            seconds: batch_interval,
        }),
        run: gateway,
        replace_existing: true,
        next_run_time: NextRunTime::Unset,
        misfire_grace_seconds: misfire,
        max_instances: None,
    })?;

    if !setting_flag(&inputs.general_settings, "disable_spend_logs")?
        && let Some(start) = &inputs.handles.spend_logs_monitor
    {
        start();
    }
    Ok(())
}

fn budget_interval<R>(inputs: &BackgroundJobInputs, rng: &mut R) -> Result<u64, BackgroundJobError>
where
    R: Rng + ?Sized,
{
    let minimum = setting_integer(
        &inputs.general_settings,
        &inputs.environment,
        "proxy_budget_rescheduler_min_time",
        "PROXY_BUDGET_RESCHEDULER_MIN_TIME",
        DEFAULT_BUDGET_MIN_SECONDS,
    )?;
    let maximum = setting_integer(
        &inputs.general_settings,
        &inputs.environment,
        "proxy_budget_rescheduler_max_time",
        "PROXY_BUDGET_RESCHEDULER_MAX_TIME",
        DEFAULT_BUDGET_MAX_SECONDS,
    )?;
    if maximum < minimum {
        return Err(BackgroundJobError::BudgetRange { minimum, maximum });
    }
    let span = maximum.saturating_sub(minimum).min(BUDGET_OFFSET_MAX);
    let offset = rng.random_range(0_i64..=span);
    let interval = minimum
        .checked_add(offset)
        .ok_or_else(|| BackgroundJobError::OutOfRange {
            name: "proxy_budget_rescheduler_min_time".to_owned(),
        })?;
    interval_seconds(interval, "proxy_budget_rescheduler_min_time")
}

fn batch_interval<R>(inputs: &BackgroundJobInputs, rng: &mut R) -> Result<u64, BackgroundJobError>
where
    R: Rng + ?Sized,
{
    let base = setting_integer(
        &inputs.general_settings,
        &inputs.environment,
        "proxy_batch_write_at",
        "PROXY_BATCH_WRITE_AT",
        DEFAULT_BATCH_WRITE_SECONDS,
    )?;
    let offset = rng.random_range(0_i64..=BATCH_OFFSET_MAX);
    let interval = base
        .checked_add(offset)
        .ok_or_else(|| BackgroundJobError::OutOfRange {
            name: "proxy_batch_write_at".to_owned(),
        })?;
    interval_seconds(interval, "proxy_batch_write_at")
}
