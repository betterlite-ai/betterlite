use crate::background_jobs::{
    BackgroundJobInputs, ModelInfoRefresh, ModelInfoRefreshInputs, RegisteredJobs,
    register_background_jobs, register_model_info_refresh,
};
use crate::db_config_overlay::state::settings_mapping;
use crate::job_scheduler::{BoxFuture, JobFn, SystemClock as JobSystemClock, env::JobDefaults};
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::initialize::CliModelConfig;
use crate::lifespan::ports::{
    AgentGrantMigration, Db, Env, StartupSteps, StepError, StepFuture, StepResult, StepUnit,
    TracingSession,
};
use crate::lifespan::production::{
    ProductionStartup, RNG_SEED_ERROR, VERBOSE_TARGETS, config_json,
};
use crate::proxy_state::ProxyState;
use crate::startup_checks::database_steps::{
    OpenDatabase, lifecycle::LifecycleInputs, migrate_agent_grants, migrate_passwords,
    open_database, run_migrations, settings,
};
use crate::startup_checks::detectors::attach_router_to_detectors;
use crate::startup_checks::jwt::init_jwt_auth;
use crate::startup_checks::stores::agents::RegistryAgents;
use crate::startup_checks::ui_settings::sync_ui_settings;
use crate::verbose_levels::{LevelPlan, LogLevel};
use betterlite_auth::{agent_registry::AgentRegistry, jwt_claims::handler::JwtHandler};
use betterlite_config::{
    sections::settings::{Section, SettingsStore},
    types::Config,
};
use betterlite_db::auth_reconnect::clock::SystemClock;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::db_lifecycle::HealthFailureReporter;
use betterlite_guardrails::prompt_injection::hook::PromptInjectionDetection;
use betterlite_guardrails::prompt_injection::pool::HeuristicsPool;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_management::ui_settings_state::projection::GeneralSettingsTarget;
use betterlite_server_management::ui_settings_state::repository::{
    DatabaseUiSettingsRepository, UiSettingsRepository,
};
use betterlite_server_ops::coord_redis_boot::settings::{
    CoordinationGeneralSettings, CoordinationRedisSettings,
};
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};
use rust_decimal::Decimal;
use std::io;
use std::sync::{Arc, PoisonError};
use tracing_subscriber::filter::LevelFilter;
impl StartupSteps for ProductionStartup {
    fn apply_verbose_levels(&self, plan: LevelPlan) {
        let Some(mut targets) = self.reload.clone_current() else {
            return;
        };
        let levels = [plan.package, plan.router, plan.proxy];
        for (target, level) in VERBOSE_TARGETS.into_iter().zip(levels) {
            let filter = match level {
                Some(LogLevel::Info) => LevelFilter::INFO,
                Some(LogLevel::Debug) => LevelFilter::DEBUG,
                None => continue,
            };
            targets = targets.with_target(target, filter);
        }
        if let Err(error) = self.reload.modify(|held| *held = targets) {
            tracing::warn!("Could not apply the configured log levels: {error}");
        }
    }
    fn coordination_settings(&self, config: &Config) -> StepResult<CoordinationGeneralSettings> {
        CoordinationRedisSettings::from_config(&config_json(&config.document.values))
            .map(|settings| settings.general_settings)
            .map_err(|error| StepError::new("coordination_settings", error))
    }
    fn max_budget(&self, config: &Config) -> Decimal {
        config.sections.auth_key_validation.max_budget
    }
    fn database_setup<'a>(
        &'a self,
        config: &'a Config,
        env: &'a Env,
        lookup: &'a SecretLookup,
        reporter: Arc<dyn HealthFailureReporter>,
    ) -> StepFuture<'a, Option<OpenDatabase>> {
        Box::pin(async move {
            let secrets = settings::startup_secrets(config, env, lookup)
                .map_err(|error| StepError::new("database_setup", error))?;
            *self
                .master_key
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = secrets.master_key;
            let inputs = LifecycleInputs {
                writer_generation: None,
                reader_generation: None,
                reporter,
                clock: Arc::new(SystemClock),
                health_check_disabled: secrets.health_check_disabled,
                reader: None,
                state: Arc::new(ProxyState::default()),
            };
            open_database(config, env, None, Arc::new(Availability::default()), inputs)
                .await
                .map_err(|error| StepError::new("database_setup", error))
        })
    }
    fn migrations<'a>(&'a self, db: Db<'a>, cfg: &'a Config) -> StepUnit<'a> {
        Box::pin(run_migrations_step(self, db, cfg))
    }
    fn password_migration<'a>(&'a self, db: Db<'a>) -> StepFuture<'a, String> {
        Box::pin(async move {
            migrate_passwords(db)
                .await
                .map_err(|error| StepError::new("password_migration", error))
        })
    }
    fn agent_grant_migration<'a>(
        &'a self,
        db: Db<'a>,
        agents: Arc<AgentRegistry>,
    ) -> StepFuture<'a, AgentGrantMigration> {
        Box::pin(async move {
            migrate_agent_grants(&agents, db)
                .await
                .map_err(|error| StepError::new("agent_grant_migration", error))
        })
    }
    #[rustfmt::skip]
    fn select_usage_redis<'a>(&'a self, db: Option<Db<'a>>, cfg: &'a Config, env: &'a Env, lookup: &'a SecretLookup) -> StepFuture<'a, Option<Arc<RedisCache>>> {
        Box::pin(super::redis::attach_usage_redis(db, cfg, env, lookup))
    }
    #[rustfmt::skip]
    fn build_buffer_redis<'a>(&'a self, usage_redis: Option<&'a Arc<RedisCache>>, cfg: &'a Config, env: &'a Env) -> StepFuture<'a, Option<Arc<RedisCache>>> {
        Box::pin(super::redis::build_buffer(usage_redis, cfg, env))
    }
    fn jwt_auth<'a>(
        &'a self,
        _cache: &'a Arc<GatewayAuthCache>,
        cfg: &'a Config,
        agents: Arc<AgentRegistry>,
    ) -> StepFuture<'a, JwtHandler> {
        Box::pin(build_jwt_auth(cfg, agents))
    }
    fn install_cli_model<'m>(&'m self, model: &'m CliModelConfig) -> StepFuture<'m, ()> {
        Box::pin(async move {
            if model.model.is_some() {
                let error = io::Error::other("the --model quick start is not supported yet");
                return Err(StepError::new("install_cli_model", error));
            }
            Ok::<(), StepError>(())
        })
    }
    fn prompt_injection<'a>(&'a self, cfg: &'a Config) -> StepUnit<'a> {
        Box::pin(attach_prompt_injection(cfg))
    }
    fn proxy_budget<'a>(&'a self, db: Db<'a>, cfg: &'a Config) -> StepUnit<'a> {
        Box::pin(async move { super::budget::seed_proxy_budget(self, db, cfg) })
    }
    fn warm_spend<'a>(&'a self, db: Db<'a>, cfg: &'a Config) -> StepUnit<'a> {
        Box::pin(async move { super::budget::warm_spend(self, db, cfg) })
    }
    fn register_jobs(&self, inputs: BackgroundJobInputs) -> StepFuture<'_, RegisteredJobs> {
        Box::pin(async move {
            let mut rng = StdRng::try_from_rng(&mut SysRng)
                .map_err(|_| StepError::new("register_jobs", io::Error::other(RNG_SEED_ERROR)))?;
            let jobs = register_background_jobs(inputs, &mut rng).await;
            jobs.map_err(|error| StepError::new("register_jobs", error))
        })
    }
    fn default_team_budgets<'a>(&'a self, db: Db<'a>, cfg: &'a Config) -> StepUnit<'a> {
        Box::pin(async move { super::budget::update_team_budgets(self, db, cfg).await })
    }
    fn ui_settings<'a>(&'a self, db: Db<'a>, cfg: &'a Config) -> StepUnit<'a> {
        Box::pin(sync_ui_settings_step(db, cfg))
    }
    fn background_health_checks<'a>(&'a self, db: Option<Db<'a>>, cfg: &'a Config) -> StepUnit<'a> {
        Box::pin(spawn_background_health(self, db, cfg))
    }
    fn adaptive_router_flusher(&self) -> StepUnit<'_> {
        Box::pin(async { Ok::<(), StepError>(()) })
    }
    fn model_info_refresh<'a>(
        &'a self,
        cfg: &'a Config,
        env: &'a Env,
    ) -> StepFuture<'a, ModelInfoRefresh> {
        Box::pin(refresh_schedule(cfg, env))
    }
    fn roi_scheduled_sync<'a>(&'a self, _db: Db<'a>, _cfg: &'a Config) -> StepUnit<'a> {
        Box::pin(async { Ok::<(), StepError>(()) })
    }
    fn start_tracing(&self) -> StepFuture<'_, Option<Box<dyn TracingSession>>> {
        Box::pin(async { Ok::<Option<Box<dyn TracingSession>>, StepError>(None) })
    }
}
async fn run_migrations_step(
    startup: &ProductionStartup,
    db: Db<'_>,
    cfg: &Config,
) -> StepResult<()> {
    let key = startup.cached_master_key(cfg);
    run_migrations(db, cfg, key.as_ref())
        .await
        .map(|_| ())
        .map_err(|error| StepError::new("migrations", error))
}
async fn build_jwt_auth(cfg: &Config, agents: Arc<AgentRegistry>) -> StepResult<JwtHandler> {
    let lookup = Arc::new(RegistryAgents { registry: agents });
    let handler = init_jwt_auth(&cfg.sections.jwt_settings, lookup, JwtHandler::default());
    Ok(handler)
}
async fn attach_prompt_injection(cfg: &Config) -> StepResult<()> {
    let pi = &cfg.sections.prompt_injection;
    let pool = HeuristicsPool::new(pi.heuristics_max_threads, pi.heuristics_timeout);
    let mut detectors = vec![PromptInjectionDetection::new(
        pi.params.clone(),
        pi.similarity_threshold,
        pool,
    )];
    let names: Vec<String> = cfg
        .model_list
        .iter()
        .map(|item| item.model_name.clone())
        .collect();
    let model_names = (!names.is_empty()).then_some(names.as_slice());
    attach_router_to_detectors(&mut detectors, model_names)
        .map_err(|error| StepError::new("prompt_injection", error))
}
fn general_settings_store(cfg: &Config) -> SettingsStore {
    let mut settings = SettingsStore::from(Section::GeneralSettings);
    let general = config_json(&cfg.document.general_settings);
    settings.load_yaml(settings_mapping(Some(&general)));
    settings
}
async fn sync_ui_settings_step(db: Db<'_>, cfg: &Config) -> StepResult<()> {
    let repository = DatabaseUiSettingsRepository {
        store: db.store.as_ref(),
        availability: db.availability.as_ref(),
    };
    let repository_port: &dyn UiSettingsRepository = &repository;
    let mut settings = general_settings_store(cfg);
    let target = GeneralSettingsTarget::Store(&mut settings);
    sync_ui_settings(Some(repository_port), target).await;
    Ok(())
}
async fn spawn_background_health(
    startup: &ProductionStartup,
    db: Option<Db<'_>>,
    cfg: &Config,
) -> StepResult<()> {
    if cfg.sections.health_check_settings.background_health_checks {
        super::health::spawn(startup, db, cfg)?;
    }
    Ok(())
}
async fn refresh_schedule(cfg: &Config, env: &Env) -> StepResult<ModelInfoRefresh> {
    let defaults =
        JobDefaults::from_env(env).map_err(|error| StepError::new("model_info_refresh", error))?;
    let general_settings = general_settings_store(cfg);
    let refresh: JobFn = Arc::new(|| -> BoxFuture<'static, ()> { Box::pin(async {}) });
    let inputs = ModelInfoRefreshInputs {
        clock: Arc::new(JobSystemClock),
        defaults,
        general_settings,
        refresh,
    };
    register_model_info_refresh(None, inputs)
        .map_err(|error| StepError::new("model_info_refresh", error))
}
