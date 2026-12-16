use super::super::ProductionStartup;
use crate::lifespan::ports::{Db, StepResult};
use crate::lifespan::production::HEALTH_SAVE_DEADLINE_SECONDS;
use crate::startup_checks::stores::health_probe::DatabaseHealthProbe;
use async_trait::async_trait;
use betterlite_config::types::Config;
use betterlite_db::health_check_rows::HealthCheckRows;
use betterlite_db::ptu::store::sleeper::TokioSleeper;
use betterlite_db::queues::pod_lock::cache::RedisLockCache;
use betterlite_models::catalog::ModelCatalog;
use betterlite_server::health_shared::background::{
    BackgroundHealthLoop, SAVE_DEADLINE, background_loop,
};
use betterlite_server::health_shared::probe::SharedHealthProbe;
use betterlite_server::health_shared::results::HealthResultsCache;
use betterlite_server::health_status_routes::state::{HealthCycleState, SystemRandom};
use betterlite_server_management::health_cycle::ports::{
    ProbeFailure, ProbeRequest, ProbeResponse, ProviderHealth,
};
use betterlite_server_management::model_deprecation::clock::SystemClock;
use std::sync::Arc;
use uuid::Uuid;

const UNWIRED_MESSAGE: &str = "provider health checks are not wired yet";
struct UnwiredProvider;
#[async_trait]
impl ProviderHealth for UnwiredProvider {
    async fn check(&self, _request: ProbeRequest) -> Result<ProbeResponse, ProbeFailure> {
        Err(ProbeFailure::internal(String::from(UNWIRED_MESSAGE)))
    }
}
pub(super) fn spawn(steps: &ProductionStartup, db: Option<Db<'_>>, cfg: &Config) -> StepResult<()> {
    let Some(handle) = db else {
        return Ok(());
    };
    let settings = &cfg.sections.health_check_settings;
    let probe: Arc<dyn SharedHealthProbe> = Arc::new(DatabaseHealthProbe {
        database: handle.clone(),
        cycle: HealthCycleState {
            provider: Arc::new(UnwiredProvider),
            models: Arc::new(ModelCatalog::default()),
            policy: cfg.sections.health_probe_policy.clone(),
            catalog: None,
            random: Arc::new(SystemRandom),
        },
        tasks: steps.tasks.clone(),
        deadline_seconds: HEALTH_SAVE_DEADLINE_SECONDS,
    });
    let store = Some(Arc::new(HealthCheckRows {
        store: (*handle.store).clone(),
        new_id: Arc::new(|| Uuid::new_v4().to_string()),
    }));
    let cycle = BackgroundHealthLoop::<HealthCheckRows, RedisLockCache> {
        interval_seconds: settings.health_check_interval,
        details: settings.health_check_details,
        max_concurrency: settings.health_check_concurrency,
        manager: None,
        probe,
        deployments: None,
        results: Arc::new(HealthResultsCache::default()),
        store,
        lock: None,
        health_state: None,
        clock: Arc::new(SystemClock),
        save_deadline: SAVE_DEADLINE,
        tasks: steps.tasks.clone(),
    };
    let _handle = steps.tasks.spawn(background_loop(cycle, TokioSleeper));
    Ok(())
}
