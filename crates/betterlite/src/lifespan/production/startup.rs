use std::future;
use std::io;
use std::sync::{Arc, PoisonError};

use betterlite_auth::{agent_registry::AgentRegistry, jwt_claims::handler::JwtHandler};
use betterlite_config::sections::settings::SettingsStore;
use betterlite_config::types::Config;
use betterlite_core::model_catalog_fetch::{HttpFetch, TokioSleep};
use betterlite_models::reload::CatalogService;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_server::app::admin::roi::RoiSlot;
use betterlite_server::app::agents::auth_ports::jwt_agents::RegistryJwtAgents;
use betterlite_server::spend::runtime::SpendRuntimeSlot;
use betterlite_server_ops::coord_redis_boot::settings::{
    CoordinationGeneralSettings, CoordinationRedisSettings,
};
use betterlite_server_ops::periodic_reloads::sources::JitterFactory as _;
use futures_util::future::OptionFuture;
use jiff::tz::TimeZoneDatabase;
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};
use rust_decimal::Decimal;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::ProductionStartup;
use super::model_cost::{CostMapSeed, seed_cost_map};
use super::roi::register_roi_refresh;
use super::{RngSeedFailure, config_json};
use crate::background_jobs::{
    BackgroundJobInputs, ModelInfoRefresh, ModelInfoRefreshInputs, RegisteredJobs,
    register_background_jobs, register_model_info_refresh,
};
use crate::job_scheduler::{
    JobFn, ProxyScheduler, SystemClock as JobSystemClock, env::JobDefaults,
};
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::error::StepError;
use crate::lifespan::initialize::CliModelConfig;
use crate::lifespan::ports::{
    AgentGrantMigration, DatabaseSetupInputs, Db, Env, ModelInfoRefreshRequest, StartupSteps,
    StepFuture, StepResult, StepUnit, TracingSession, UsageRedisInputs,
};
use crate::startup_checks::database_steps::{
    OpenDatabase, migrate_agent_grants, migrate_passwords,
};
use crate::startup_checks::jwt::init_jwt_auth;
use crate::verbose_levels::LevelPlan;
use betterlite_server_ops::periodic_reloads::sources::CatalogJitter;

fn register_job_inputs(inputs: BackgroundJobInputs) -> StepFuture<'static, RegisteredJobs> {
    Box::pin(async move {
        let mut rng = StdRng::try_from_rng(&mut SysRng)
            .map_err(|source| StepError::new("register_jobs", RngSeedFailure { source }))?;
        let jobs = register_background_jobs(inputs, &mut rng).await;
        jobs.map_err(|error| StepError::new("register_jobs", error))
    })
}

fn take_background_job_inputs(
    startup: &ProductionStartup,
) -> StepFuture<'_, Option<RegisteredJobs>> {
    Box::pin(async move {
        let pending = {
            let slot = &startup.resources;
            let mut held = slot.lock().unwrap_or_else(PoisonError::into_inner);
            held.background_jobs.take()
        };
        match pending {
            Some(inputs) => register_job_inputs(inputs).await.map(Some),
            None => Ok(None),
        }
    })
}

impl StartupSteps for ProductionStartup {
    fn apply_verbose_levels(&self, plan: LevelPlan) {
        super::startup_helpers::apply_verbose_levels(self, plan);
    }
    fn configure_timezones<'run>(&'run self, config: &'run Config) -> StepUnit<'run> {
        Box::pin(super::startup_helpers::configure_timezones(self, config))
    }
    fn timezones(&self) -> TimeZoneDatabase {
        self.zone_database()
    }
    fn spend_runtime(&self) -> SpendRuntimeSlot {
        Arc::clone(&self.spend_runtime)
    }
    fn configure_runtime(&self, tasks: TaskTracker, health_cancel: CancellationToken) {
        let mut runtime = self.runtime.lock().unwrap_or_else(PoisonError::into_inner);
        runtime.tasks = tasks;
        runtime.health_cancel = health_cancel;
    }
    fn seed_cost_map<'run>(
        &'run self,
        service: &'run Arc<CatalogService>,
        fetch: &'run Arc<HttpFetch>,
    ) -> StepUnit<'run> {
        Box::pin(async move {
            let jitter = CatalogJitter::try_new()
                .map_err(|error| StepError::new("seed_cost_map", error))?
                .create();
            let seed = CostMapSeed {
                service: Arc::clone(service),
                client: Arc::clone(fetch),
                sleeper: Arc::new(TokioSleep),
                jitter,
                tasks: self.tasks(),
                cancel: self.health_cancel(),
            };
            seed_cost_map(seed).await;
            Ok::<(), StepError>(())
        })
    }
    fn coordination_settings(&self, config: &Config) -> StepResult<CoordinationGeneralSettings> {
        CoordinationRedisSettings::from_config(&config_json(&config.document.values))
            .map(|settings| settings.general_settings)
            .map_err(|error| StepError::new("coordination_settings", error))
    }
    fn max_budget(&self, config: &Config) -> Decimal {
        config.sections.auth_key_validation.max_budget
    }
    fn database_setup<'run>(
        &'run self,
        inputs: DatabaseSetupInputs<'run>,
    ) -> StepFuture<'run, Option<OpenDatabase>> {
        Box::pin(super::startup_helpers::database_setup(self, inputs))
    }
    fn migrations<'run>(&'run self, db: Db<'run>, cfg: &'run Config) -> StepUnit<'run> {
        Box::pin(super::startup_helpers::migrate_step(self, db, cfg))
    }
    fn password_migration<'run>(&'run self, db: Db<'run>) -> StepFuture<'run, String> {
        Box::pin(async move {
            migrate_passwords(db)
                .await
                .map_err(|error| StepError::new("password_migration", error))
        })
    }
    fn agent_grant_migration<'run>(
        &'run self,
        db: Db<'run>,
        agents: Arc<AgentRegistry>,
    ) -> StepFuture<'run, AgentGrantMigration> {
        Box::pin(async move {
            migrate_agent_grants(&agents, db)
                .await
                .map_err(|error| StepError::new("agent_grant_migration", error))
        })
    }
    fn select_usage_redis<'run>(
        &'run self,
        inputs: UsageRedisInputs<'run>,
    ) -> StepFuture<'run, Option<Arc<RedisCache>>> {
        Box::pin(super::redis::attach_usage_redis(inputs))
    }
    fn build_buffer_redis<'run>(
        &'run self,
        usage_redis: Option<&'run Arc<RedisCache>>,
        cfg: &'run Config,
        env: &'run Env,
        factory: &'run Arc<LiveClientFactory>,
    ) -> StepFuture<'run, Option<Arc<RedisCache>>> {
        Box::pin(super::redis::build_buffer(
            usage_redis,
            cfg,
            env,
            Arc::clone(factory),
        ))
    }
    fn jwt_auth<'run>(
        &'run self,
        _cache: &'run Arc<GatewayAuthCache>,
        cfg: &'run Config,
        agents: Arc<AgentRegistry>,
    ) -> StepFuture<'run, JwtHandler> {
        Box::pin(async move {
            let settings = &cfg.sections.jwt_settings;
            let lookup = Arc::new(RegistryJwtAgents { registry: agents });
            Ok(init_jwt_auth(settings, lookup, JwtHandler::default()))
        })
    }
    fn install_cli_model<'model>(
        &'model self,
        model: &'model CliModelConfig,
    ) -> StepFuture<'model, ()> {
        Box::pin(async move {
            if model.cli.user_model.is_some() {
                let error = io::Error::other("the --model quick start is not supported yet");
                return Err(StepError::new("install_cli_model", error));
            }
            Ok::<(), StepError>(())
        })
    }
    fn prompt_injection<'run>(&'run self, cfg: &'run Config) -> StepUnit<'run> {
        Box::pin(async move { super::startup_helpers::attach_prompt_injection(self, cfg).await })
    }
    fn proxy_budget<'run>(&'run self, db: Db<'run>, cfg: &'run Config) -> StepUnit<'run> {
        Box::pin(async move { super::budget::seed_proxy_budget(self, db, cfg) })
    }
    fn warm_spend<'run>(
        &'run self,
        db: Db<'run>,
        cfg: &'run Config,
        cache: &'run Arc<GatewayAuthCache>,
    ) -> StepUnit<'run> {
        Box::pin(future::ready({
            super::budget::warm_spend(self, db, cfg, cache);
            Ok(())
        }))
    }
    fn register_jobs(&self, inputs: BackgroundJobInputs) -> StepFuture<'_, RegisteredJobs> {
        register_job_inputs(inputs)
    }
    fn background_jobs(&self) -> StepFuture<'_, Option<RegisteredJobs>> {
        take_background_job_inputs(self)
    }
    fn default_team_budgets<'run>(&'run self, db: Db<'run>, cfg: &'run Config) -> StepUnit<'run> {
        super::budget::update_team_budgets(self, db, cfg)
    }
    fn ui_settings<'run>(
        &'run self,
        db: Db<'run>,
        cfg: &'run Config,
    ) -> StepFuture<'run, SettingsStore> {
        Box::pin(super::startup_helpers::ui_settings_step(self, db, cfg))
    }
    fn general_settings_store(&self, config: &Config) -> SettingsStore {
        let settings = super::startup_helpers::general_settings_store(config);
        self.retain_live_settings(settings)
    }
    fn background_health_checks<'run>(
        &'run self,
        db: Option<Db<'run>>,
        cfg: &'run Config,
    ) -> StepUnit<'run> {
        super::health::background_health_checks(self, db, cfg)
    }
    fn adaptive_router_flusher(&self) -> StepUnit<'_> {
        Box::pin(async { Ok::<(), StepError>(()) })
    }
    fn router_refresh<'run>(
        &'run self,
        cfg: &'run Config,
        env: &'run Env,
    ) -> StepFuture<'run, Option<JobFn>> {
        Box::pin(super::router::router_refresh(self, cfg, env))
    }
    fn model_info_refresh<'run>(
        &'run self,
        request: ModelInfoRefreshRequest<'run>,
    ) -> StepFuture<'run, ModelInfoRefresh> {
        Box::pin(async move {
            let ModelInfoRefreshRequest {
                config,
                env,
                refresh,
                scheduler,
                general_settings,
            } = request;
            let defaults = JobDefaults::from_env(env)
                .map_err(|error| StepError::new("model_info_refresh", error))?;
            let refresh_job = match refresh {
                Some(job) => job,
                None => self.router_refresh(config, env).await?.ok_or_else(|| {
                    StepError::new(
                        "model_info_refresh",
                        io::Error::other("no model info refresh operation is available"),
                    )
                })?,
            };
            let inputs = ModelInfoRefreshInputs {
                clock: Arc::new(JobSystemClock),
                defaults,
                general_settings,
                refresh: refresh_job,
            };
            let mut held = OptionFuture::from(scheduler.map(AsyncMutex::lock)).await;
            register_model_info_refresh(held.as_deref_mut(), inputs)
                .map_err(|error| StepError::new("model_info_refresh", error))
        })
    }
    fn roi_scheduled_sync<'run>(
        &'run self,
        scheduler: &'run AsyncMutex<ProxyScheduler>,
        roi: Arc<RoiSlot>,
    ) -> StepUnit<'run> {
        Box::pin(async move {
            register_roi_refresh(&mut *scheduler.lock().await, roi)
                .map_err(|error| StepError::new("roi_scheduled_sync", error))
        })
    }
    fn start_tracing(&self) -> StepFuture<'_, Option<Box<dyn TracingSession>>> {
        Box::pin(async { Ok::<Option<Box<dyn TracingSession>>, StepError>(None) })
    }
}
