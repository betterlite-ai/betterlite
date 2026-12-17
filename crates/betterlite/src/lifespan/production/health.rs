use std::future::Future;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::types::Config;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::health_check_rows::HealthCheckRows;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::ptu::store::sleeper::Sleeper;
use betterlite_db::queues::pod_lock::cache::RedisLockCache;
use betterlite_models::catalog::ModelCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_server::health_shared::background::{
    BackgroundHealthLoop, DeploymentSource, SAVE_DEADLINE, background_loop,
};
use betterlite_server::health_shared::probe::SharedHealthProbe;
use betterlite_server::health_status_routes::state::{HealthCycleState, SystemRandom};
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server_management::health_cycle::ports::{
    ProbeFailure, ProbeRequest, ProbeResponse, ProviderHealth,
};
use betterlite_server_management::model_deprecation::clock::SystemClock;
use futures_util::future::{Either, select};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::ProductionStartup;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::ports::{Db, StepUnit};
use crate::lifespan::production::HEALTH_SAVE_DEADLINE_SECONDS;
use crate::startup_checks::stores::health_probe::DatabaseHealthProbe;

const UNWIRED_MESSAGE: &str = "provider health checks are not wired yet";
struct UnwiredProvider;
#[async_trait]
impl ProviderHealth for UnwiredProvider {
    async fn check(&self, _request: ProbeRequest) -> Result<ProbeResponse, ProbeFailure> {
        Err(ProbeFailure::internal(String::from(UNWIRED_MESSAGE)))
    }
}
struct CancellableSleeper {
    cancel: CancellationToken,
}
impl Sleeper for CancellableSleeper {
    fn sleep(&mut self, duration: Duration) -> impl Future<Output = ()> + Send {
        let cancel = self.cancel.clone();
        async move {
            let timer = Box::pin(sleep(duration));
            let stopped = Box::pin(cancel.cancelled());
            match select(timer, stopped).await {
                Either::Left(((), _)) | Either::Right(((), _)) => {}
            }
        }
    }
}
fn unconnected_handle() -> DatabaseHandle {
    DatabaseHandle {
        store: Arc::new(PostgresStore { pool: None }),
        availability: Arc::new(Availability::default()),
    }
}
struct RouterDeployments {
    router: Arc<RouterHandle>,
}
impl DeploymentSource for RouterDeployments {
    fn snapshot(&self) -> Option<Vec<DeploymentSpec>> {
        self.router
            .get()
            .map(|router| router.catalog_snapshot().models.clone())
    }
}
fn deployment_source(steps: &ProductionStartup) -> Arc<dyn DeploymentSource> {
    let slot = &steps.resources;
    let resources = slot.lock().unwrap_or_else(PoisonError::into_inner);
    let installed = resources.deployment_source.clone();
    let router = resources
        .router
        .clone()
        .unwrap_or_else(|| Arc::new(RouterHandle::default()));
    drop(resources);
    installed.unwrap_or_else(|| Arc::new(RouterDeployments { router }))
}
pub(super) fn spawn(steps: &ProductionStartup, db: Option<Db<'_>>, cfg: &Config) {
    let settings = &cfg.sections.health_check_settings;
    let (tasks, cancel) = (steps.tasks(), steps.health_cancel());
    let deployments = Some(deployment_source(steps));
    let probe: Arc<dyn SharedHealthProbe> = Arc::new(DatabaseHealthProbe {
        database: db.cloned().unwrap_or_else(unconnected_handle),
        cycle: HealthCycleState {
            provider: Arc::new(UnwiredProvider),
            models: Arc::new(ModelCatalog::default()),
            policy: cfg.sections.health_probe_policy.clone(),
            catalog: None,
            random: Arc::new(SystemRandom),
        },
        tasks: tasks.clone(),
        deadline_seconds: HEALTH_SAVE_DEADLINE_SECONDS,
    });
    let store = db.map(|handle| {
        Arc::new(HealthCheckRows {
            store: (*handle.store).clone(),
            new_id: Arc::new(|| Uuid::new_v4().to_string()),
        })
    });
    let results = {
        let slot = &steps.resources;
        let held = slot.lock().unwrap_or_else(PoisonError::into_inner);
        held.health_results
            .clone()
            .unwrap_or_else(|| Arc::new(HealthResultsCache::default()))
    };
    let cycle = BackgroundHealthLoop::<HealthCheckRows, RedisLockCache> {
        interval_seconds: settings.health_check_interval,
        details: settings.health_check_details,
        max_concurrency: settings.health_check_concurrency,
        manager: None,
        probe,
        deployments,
        results,
        store,
        lock: None,
        health_state: None,
        clock: Arc::new(SystemClock),
        save_deadline: SAVE_DEADLINE,
        tasks: tasks.clone(),
    };
    let _handle = tasks.spawn(background_loop(cycle, CancellableSleeper { cancel }));
}
pub(super) fn background_health_checks<'run>(
    steps: &'run ProductionStartup,
    db: Option<Db<'run>>,
    cfg: &'run Config,
) -> StepUnit<'run> {
    if !cfg.sections.health_check_settings.background_health_checks {
        return Box::pin(async { Ok(()) });
    }
    Box::pin(async move {
        spawn(steps, db, cfg);
        Ok(())
    })
}
