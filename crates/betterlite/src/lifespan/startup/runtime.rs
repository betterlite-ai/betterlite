use std::sync::Arc;

use super::Runner;
use super::jobs::{self, JobSources};
use crate::background_jobs::ModelInfoRefresh;
use crate::background_jobs::ports::WorkerHeartbeat;
use crate::job_scheduler::ProxyScheduler;
use crate::lifespan::error::LifespanError;
use crate::lifespan::ports::ModelInfoRefreshRequest;

// what runtime() hands to stop: the model info job, the scheduler and its one worker heartbeat
type Registered = (
    Option<ModelInfoRefresh>,
    Option<ProxyScheduler>,
    Option<Arc<dyn WorkerHeartbeat>>,
);

// initialize_scheduled_background_jobs runs only with a database, after the deployment sync and before the team budgets
pub(super) async fn runtime(
    runner: &Runner<'_>,
    sources: Option<JobSources<'_>>,
) -> Result<Registered, LifespanError> {
    let (startup, config) = (runner.inputs.startup.as_ref(), &runner.inputs.config);
    let database = sources.map(|borrowed| borrowed.database);
    let mut registered = None;
    let general_settings = if let Some(borrowed) = sources {
        let inputs = jobs::registration(runner, borrowed).await?;
        registered = Some(startup.register_jobs(inputs).await?);
        startup
            .default_team_budgets(borrowed.database, config)
            .await?;
        startup.ui_settings(borrowed.database, config).await?
    } else {
        startup.general_settings_store(config)
    };
    startup.background_health_checks(database, config).await?;
    startup.adaptive_router_flusher().await?;
    let env = &runner.inputs.environment;
    let configured_refresh = startup.router_refresh(config, env).await?;
    let refresh = startup
        .model_info_refresh(ModelInfoRefreshRequest {
            config,
            env,
            refresh: configured_refresh,
            scheduler: registered.as_mut().map(|held| &mut held.scheduler),
            general_settings,
        })
        .await?;
    let model_info = match refresh {
        ModelInfoRefresh::Disabled => None,
        other @ (ModelInfoRefresh::Proxy | ModelInfoRefresh::Private(_)) => Some(other),
    };
    if let Some(handle) = database {
        startup.roi_scheduled_sync(handle, config).await?;
    }
    let (scheduler, heartbeat) = registered
        .map(|held| (held.scheduler, held.heartbeat))
        .unzip();
    Ok((model_info, scheduler, heartbeat))
}
