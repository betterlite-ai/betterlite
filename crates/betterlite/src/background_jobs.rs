pub mod heartbeat;
pub mod inputs;
pub mod model_info;
pub mod ports;

pub mod error;
mod register;
mod triggers;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use betterlite_openai::compatible_models::MODEL_INFO_REFRESH_SECONDS;
use rand::Rng;

use crate::job_scheduler::triggers::IntervalTrigger;
use crate::job_scheduler::{JobSpec, ProxyScheduler};
use crate::scheduled_job_stagger::NextRunTime;

pub type BackgroundJobError = error::BackgroundJobError;
pub type BackgroundJobHandles = inputs::BackgroundJobHandles;
pub type BackgroundJobInputs = inputs::BackgroundJobInputs;
pub type ModelInfoRefresh = model_info::ModelInfoRefresh;
pub type ModelInfoRefreshInputs = model_info::ModelInfoRefreshInputs;
pub type RegisteredJobs = inputs::RegisteredJobs;

pub(crate) const PROXY_WORKER_HEARTBEAT_JOB_ID: &str = "proxy_worker_heartbeat_job";
pub(crate) const RESET_BUDGET_JOB_ID: &str = "reset_budget_job";
pub(crate) const UPDATE_SPEND_JOB_ID: &str = "update_spend_job";
pub(crate) const UPDATE_DAILY_TAG_SPEND_JOB_ID: &str = "update_daily_tag_spend_job";
pub(crate) const PERIODIC_RELOAD_JOB_ID: &str = "periodic_reload_job";
pub(crate) const ADD_DEPLOYMENT_JOB_ID: &str = "add_deployment_job";
pub(crate) const RELOAD_SEARCH_TOOLS_JOB_ID: &str = "reload_search_tools_job";
pub(crate) const RELOAD_MCP_SERVERS_JOB_ID: &str = "reload_mcp_servers_job";
pub(crate) const KEY_ROTATION_JOB_ID: &str = "key_rotation_job";
pub(crate) const SPEND_CAPTURE_RATE_CHECK_JOB_ID: &str = "spend_capture_rate_check_job";
pub(crate) const PROMETHEUS_BUDGET_METRICS_JOB_ID: &str = "prometheus_budget_metrics_job";
pub(crate) const MODEL_INFO_REFRESH_JOB_ID: &str = "refresh_model_info";

pub async fn register_background_jobs<R>(
    inputs: BackgroundJobInputs,
    rng: &mut R,
) -> Result<RegisteredJobs, BackgroundJobError>
where
    R: Rng + Send + ?Sized,
{
    let mut scheduler = ProxyScheduler::new(inputs.defaults, Arc::clone(&inputs.clock));
    register::register_on(&mut scheduler, &inputs, rng).await?;
    Ok(inputs::RegisteredJobs {
        scheduler,
        heartbeat: Arc::clone(&inputs.heartbeat),
    })
}

pub fn register_model_info_refresh(
    scheduler: Option<&mut ProxyScheduler>,
    inputs: ModelInfoRefreshInputs,
) -> Result<ModelInfoRefresh, BackgroundJobError> {
    if model_info::disabled(&inputs.general_settings)? {
        return Ok(model_info::ModelInfoRefresh::Disabled);
    }
    let spec = JobSpec {
        id: MODEL_INFO_REFRESH_JOB_ID.to_owned(),
        trigger: Box::new(IntervalTrigger {
            seconds: MODEL_INFO_REFRESH_SECONDS,
        }),
        run: inputs.refresh,
        replace_existing: true,
        next_run_time: NextRunTime::Explicit(Some(inputs.clock.now())),
        misfire_grace_seconds: None,
        max_instances: Some(1),
    };
    match scheduler {
        Some(proxy) => {
            proxy.add_job(spec)?;
            Ok(model_info::ModelInfoRefresh::Proxy)
        }
        None => {
            let mut private = ProxyScheduler::new(inputs.defaults, inputs.clock);
            private.add_job(spec)?;
            private.start();
            Ok(model_info::ModelInfoRefresh::Private(private))
        }
    }
}
