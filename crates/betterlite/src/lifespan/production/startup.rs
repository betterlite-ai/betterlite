use std::io;
use std::sync::{Arc, PoisonError};

use betterlite_auth::{agent_registry::AgentRegistry, jwt_claims::handler::JwtHandler};
use betterlite_config::sections::settings::SettingsStore;
use betterlite_config::types::Config;
use betterlite_db::{auth_reconnect::clock::SystemClock, db_lifecycle::HealthFailureReporter};
use betterlite_redis::redis_cache::RedisCache;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::shared_ports::cache::CacheAttachTargets;
use betterlite_server_ops::coord_redis_boot::settings::{
    CoordinationGeneralSettings, CoordinationRedisSettings,
};
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};
use rust_decimal::Decimal;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::ProductionStartup;
use super::{RngSeedFailure, config_json};
use crate::background_jobs::{
    BackgroundJobInputs, ModelInfoRefresh, ModelInfoRefreshInputs, RegisteredJobs,
    register_background_jobs, register_model_info_refresh,
};
use crate::job_scheduler::{
    JobFn, ProxyScheduler, SystemClock as JobSystemClock, env::JobDefaults,
};
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::initialize::CliModelConfig;
use crate::lifespan::ports::{
    AgentGrantMigration, Db, Env, StartupSteps, StepError, StepFuture, StepResult, StepUnit,
    TracingSession,
};
use crate::startup_checks::database_steps::{
    OpenDatabase, migrate_agent_grants, migrate_passwords,
};
use crate::verbose_levels::LevelPlan;

impl StartupSteps for ProductionStartup {
    fn apply_verbose_levels(&self, plan: LevelPlan) {
        super::startup_helpers::apply_verbose_levels(self, plan);
    }

    fn configure_timezones(&self, config: &Config) -> StepResult<()> {
        super::startup_helpers::configure_timezones(self, config)
    }

    fn configure_runtime(&self, tasks: TaskTracker, health_cancel: CancellationToken) {
        let mut runtime = self.runtime.lock().unwrap_or_else(PoisonError::into_inner);
        runtime.tasks = tasks;
        runtime.health_cancel = health_cancel;
    }

    fn cache_targets(&self) -> Option<Arc<CacheAttachTargets>> {
        self.targets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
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
        config: &'run Config,
        env: &'run Env,
        lookup: &'run SecretLookup,
        reporter: Arc<dyn HealthFailureReporter>,
    ) -> StepFuture<'run, Option<OpenDatabase>> {
        Box::pin(async move {
            super::startup_helpers::database_setup(self, config, env, lookup, reporter).await
        })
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
        db: Option<Db<'run>>,
        cfg: &'run Config,
        env: &'run Env,
        lookup: &'run SecretLookup,
        previous: Option<&'run Arc<RedisCache>>,
        targets: Option<&'run CacheAttachTargets>,
    ) -> StepFuture<'run, Option<Arc<RedisCache>>> {
        Box::pin(super::redis::attach_usage_redis(
            db, cfg, env, lookup, previous, targets,
        ))
    }

    fn build_buffer_redis<'run>(
        &'run self,
        usage_redis: Option<&'run Arc<RedisCache>>,
        cfg: &'run Config,
        env: &'run Env,
    ) -> StepFuture<'run, Option<Arc<RedisCache>>> {
        Box::pin(super::redis::build_buffer(usage_redis, cfg, env))
    }

    fn jwt_auth<'run>(
        &'run self,
        _cache: &'run Arc<GatewayAuthCache>,
        cfg: &'run Config,
        agents: Arc<AgentRegistry>,
    ) -> StepFuture<'run, JwtHandler> {
        Box::pin(async move { Ok(super::startup_helpers::build_jwt_auth(cfg, agents)) })
    }

    fn install_cli_model<'model>(
        &'model self,
        model: &'model CliModelConfig,
    ) -> StepFuture<'model, ()> {
        Box::pin(async move {
            if model.model.is_some() {
                let error = io::Error::other("the --model quick start is not supported yet");
                return Err(StepError::new("install_cli_model", error));
            }
            Ok::<(), StepError>(())
        })
    }

    fn prompt_injection<'run>(&'run self, cfg: &'run Config) -> StepUnit<'run> {
        Box::pin(async move { super::startup_helpers::attach_prompt_injection(self, cfg) })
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
        Box::pin(async move {
            super::budget::warm_spend(self, db, cfg, cache);
            Ok::<(), StepError>(())
        })
    }

    fn register_jobs(&self, inputs: BackgroundJobInputs) -> StepFuture<'_, RegisteredJobs> {
        Box::pin(async move {
            let mut rng = StdRng::try_from_rng(&mut SysRng)
                .map_err(|source| StepError::new("register_jobs", RngSeedFailure { source }))?;
            let jobs = register_background_jobs(inputs, &mut rng).await;
            jobs.map_err(|error| StepError::new("register_jobs", error))
        })
    }

    fn background_jobs(&self) -> StepFuture<'_, Option<RegisteredJobs>> {
        Box::pin(async move {
            let pending = self
                .background_inputs
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            match pending {
                Some(inputs) => self.register_jobs(inputs).await.map(Some),
                None => Ok(None),
            }
        })
    }

    fn default_team_budgets<'run>(&'run self, db: Db<'run>, cfg: &'run Config) -> StepUnit<'run> {
        Box::pin(async move { super::budget::update_team_budgets(self, db, cfg).await })
    }

    fn ui_settings<'run>(
        &'run self,
        db: Db<'run>,
        cfg: &'run Config,
    ) -> StepFuture<'run, SettingsStore> {
        Box::pin(async move {
            let settings = super::startup_helpers::sync_ui_settings_step(db, cfg).await;
            Ok::<SettingsStore, StepError>(settings)
        })
    }

    fn general_settings_store(&self, config: &Config) -> SettingsStore {
        super::startup_helpers::general_settings_store(config)
    }

    fn background_health_checks<'run>(
        &'run self,
        db: Option<Db<'run>>,
        cfg: &'run Config,
    ) -> StepUnit<'run> {
        Box::pin(async move {
            if !cfg.sections.health_check_settings.background_health_checks {
                return Ok(());
            }
            super::health::spawn(self, db, cfg);
            Ok(())
        })
    }

    fn adaptive_router_flusher(&self) -> StepUnit<'_> {
        Box::pin(async { Ok::<(), StepError>(()) })
    }

    fn router_refresh<'run>(
        &'run self,
        cfg: &'run Config,
        env: &'run Env,
    ) -> StepResult<Option<JobFn>> {
        super::router::router_refresh(self, cfg, env)
    }

    fn model_info_refresh<'run>(
        &'run self,
        cfg: &'run Config,
        env: &'run Env,
        refresh: Option<JobFn>,
        scheduler: Option<&'run mut ProxyScheduler>,
        general_settings: SettingsStore,
    ) -> StepFuture<'run, ModelInfoRefresh> {
        Box::pin(async move {
            let defaults = JobDefaults::from_env(env)
                .map_err(|error| StepError::new("model_info_refresh", error))?;
            let refresh = match refresh {
                Some(job) => job,
                None => self.router_refresh(cfg, env)?.ok_or_else(|| {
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
                refresh,
            };
            register_model_info_refresh(scheduler, inputs)
                .map_err(|error| StepError::new("model_info_refresh", error))
        })
    }

    fn roi_scheduled_sync<'run>(&'run self, _db: Db<'run>, _cfg: &'run Config) -> StepUnit<'run> {
        Box::pin(async { Ok::<(), StepError>(()) })
    }

    fn start_tracing(&self) -> StepFuture<'_, Option<Box<dyn TracingSession>>> {
        Box::pin(async { Ok::<Option<Box<dyn TracingSession>>, StepError>(None) })
    }
}
