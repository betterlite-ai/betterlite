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
use crate::job_scheduler::{BoxFuture, JobFn};

use super::{interval_seconds, interval_spec, setting_flag, setting_integer};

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
    let (budget, batch) = intervals(inputs, rng)?;
    let misfire = Some(inputs.defaults.misfire_grace_seconds);

    inputs.heartbeat.beat().await;
    let heartbeat = Arc::clone(&inputs.heartbeat);
    let beat: JobFn = Arc::new(move || -> BoxFuture<'static, ()> {
        let tick_heartbeat = Arc::clone(&heartbeat);
        Box::pin(async move { tick_heartbeat.beat().await })
    });
    let seconds = u64::from(HEARTBEAT_INTERVAL_SECONDS);
    let beat_spec = interval_spec(PROXY_WORKER_HEARTBEAT_JOB_ID, seconds, beat, misfire);
    scheduler.insert_job(beat_spec)?;

    if !setting_flag(&inputs.general_settings, "disable_reset_budget")? {
        let factory = Arc::clone(&inputs.handles.budget_reset);
        let reset_run = factory(Arc::clone(&inputs.spend_lock));
        let reset_spec = interval_spec(RESET_BUDGET_JOB_ID, budget, reset_run, misfire);
        scheduler.insert_job(reset_spec)?;
    }

    let update_spend = Arc::clone(&inputs.handles.update_spend);
    let spend_spec = interval_spec(UPDATE_SPEND_JOB_ID, batch, update_spend, misfire);
    scheduler.insert_job(spend_spec)?;

    let tag_spend = Arc::clone(&inputs.handles.update_daily_tag_spend);
    let tag = tag_interval(batch)?;
    let tag_spec = interval_spec(UPDATE_DAILY_TAG_SPEND_JOB_ID, tag, tag_spend, misfire);
    scheduler.insert_job(tag_spec)?;

    let flush = Arc::clone(&inputs.gateway_flush);
    let accumulator = Arc::clone(&inputs.gateway_requests);
    let gateway: JobFn = Arc::new(move || -> BoxFuture<'static, ()> {
        let tick_accumulator = Arc::clone(&accumulator);
        flush(tick_accumulator)
    });
    let gateway_spec = interval_spec(GATEWAY_REQUESTS_JOB_NAME, batch, gateway, misfire);
    scheduler.insert_job(gateway_spec)?;

    start_spend_logs_monitor(inputs)?;
    Ok(())
}

fn intervals<R>(inputs: &BackgroundJobInputs, rng: &mut R) -> Result<(u64, u64), BackgroundJobError>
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
    let budget = jittered_interval(minimum, span, "proxy_budget_rescheduler_min_time", rng)?;
    let configured = setting_integer(
        &inputs.general_settings,
        &inputs.environment,
        "proxy_batch_write_at",
        "PROXY_BATCH_WRITE_AT",
        DEFAULT_BATCH_WRITE_SECONDS,
    )?;
    let batch = jittered_interval(configured, BATCH_OFFSET_MAX, "proxy_batch_write_at", rng)?;
    Ok((budget, batch))
}

// int(batch_writing_interval * DAILY_TAG_SPEND_BATCH_MULTIPLIER): mul_add rounds the product once, like Python's float multiply.
fn tag_interval(batch: u64) -> Result<u64, BackgroundJobError> {
    let batch_float = batch
        .to_f64()
        .ok_or_else(|| BackgroundJobError::OutOfRange {
            name: "proxy_batch_write_at".to_owned(),
        })?;
    let tag = batch_float
        .mul_add(DAILY_TAG_MULTIPLIER, 0.0)
        .trunc()
        .to_u64()
        .ok_or_else(|| BackgroundJobError::OutOfRange {
            name: "DAILY_TAG_SPEND_BATCH_MULTIPLIER".to_owned(),
        })?;
    let tag_float = tag.to_f64().ok_or_else(|| BackgroundJobError::OutOfRange {
        name: "DAILY_TAG_SPEND_BATCH_MULTIPLIER".to_owned(),
    })?;
    let ratio = tag_float.mul_add(batch_float.max(1.0).recip(), 0.0);
    tracing::info!(
        "Tag spend update job scheduled at {tag}s interval ({ratio:.1}x main job interval)"
    );
    Ok(tag)
}

fn start_spend_logs_monitor(inputs: &BackgroundJobInputs) -> Result<(), BackgroundJobError> {
    if !setting_flag(&inputs.general_settings, "disable_spend_logs")?
        && let Some(start) = &inputs.handles.spend_logs_monitor
    {
        start();
    }
    Ok(())
}

fn jittered_interval<R>(
    base: i64,
    span: i64,
    name: &str,
    rng: &mut R,
) -> Result<u64, BackgroundJobError>
where
    R: Rng + ?Sized,
{
    let offset = rng.random_range(0_i64..=span);
    let interval = base
        .checked_add(offset)
        .ok_or_else(|| BackgroundJobError::OutOfRange {
            name: name.to_owned(),
        })?;
    interval_seconds(interval, name)
}
