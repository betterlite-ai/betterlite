use super::redis::{RedisSelection, select_redis};
use super::{Runner, Started, Startup, boot, migrations};
use crate::background_jobs::ModelInfoRefresh;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::ProxyScheduler;
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::error::LifespanError;
use crate::lifespan::ports::{Env, ModelInfoRefreshRequest, StartupSteps, TracingSession};
use crate::lifespan::router_boot::{self, CacheBoot, CacheBootInputs};
use crate::proxy_state::ProxyState;
use crate::startup_checks::database_steps::OpenDatabase;
use crate::startup_checks::{transaction_buffer, warnings};
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::jwt_claims::handler::JwtHandler;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::disk::Clock as CacheClock;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::types::Config;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_guardrails::mcp_jwt_signer_init::JwtSignerSlot;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_prompts::registry::prompt_registry::InMemoryPromptRegistry;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::admission_control::in_flight::InFlightRequests;
use betterlite_server::credentials::registry::CredentialRegistry;
use betterlite_server::health_readiness::shutdown_state::ShutdownState;
use betterlite_server::messages_call::steps::GATED_MOCK_PARAM_NAMES;
use betterlite_server::proxy_logging::state::ProxyLogging;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::shared_ports::cache::CacheAttachTargets;
use betterlite_server::state::auth_key_lookup::failure_hook::DbFailureAlerts;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_ops::plugin_routes::config::PluginRegistry;
use rust_decimal::Decimal;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::RwLock as AsyncRwLock;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
pub(super) struct Upstream<'upstream, 'inputs> {
    pub(super) runner: &'upstream mut Runner<'inputs>,
    pub(super) prometheus_directory: Option<PathBuf>,
    pub(super) auth_cache: Arc<GatewayAuthCache>,
    pub(super) proxy_logging: Arc<ProxyLogging>,
    pub(super) failure_alerts: Arc<DbFailureAlerts>,
    pub(super) agents: Arc<AgentRegistry>,
    pub(super) lookup: Arc<SecretLookup>,
    pub(super) opened: Option<OpenDatabase>,
    pub(super) store_slot: Arc<OnceLock<Arc<PostgresStore>>>,
    pub(super) tasks: TaskTracker,
    pub(super) health_cancel: CancellationToken,
    pub(super) secrets: Arc<SecretLookup>,
    pub(super) environment: Arc<AsyncMutex<Env>>,
    pub(super) proxy_state: Arc<ProxyState>,
    pub(super) availability: Arc<Availability>,
    pub(super) spend_counter_cache: Arc<DualCache<LocalMemoryOps>>,
    pub(super) cli_sso_cache: Arc<DualCache<LocalMemoryOps>>,
    pub(super) redis_factory: Arc<LiveClientFactory>,
    pub(super) sync_values: crate::lifespan::sync_wiring::values::SyncValues,
    pub(super) router: Arc<RouterHandle>,
    pub(super) prometheus_registry:
        Arc<betterlite_prometheus::collector_registry::CollectorRegistry>,
    pub(super) in_flight: Arc<InFlightRequests>,
    pub(super) shutdown_state: Arc<ShutdownState>,
    pub(super) callbacks: Arc<AsyncRwLock<CallbackRegistry>>,
    pub(super) plugins: Arc<PluginRegistry>,
    pub(super) credentials: Arc<CredentialRegistry>,
    pub(super) jwt_signer: Arc<JwtSignerSlot>,
    pub(super) prompts: Arc<AsyncRwLock<InMemoryPromptRegistry>>,
    pub(super) python_hooks: Arc<PythonHooks>,
    pub(super) cache_targets: Arc<CacheAttachTargets>,
    pub(super) cache_clock: CacheClock,
}
struct Booted {
    redis: RedisSelection,
    cache: CacheBoot,
    jwt_handler: JwtHandler,
    model_info: Option<ModelInfoRefresh>,
    scheduler: Option<ProxyScheduler>,
    tracing: Option<Box<dyn TracingSession>>,
}
struct RuntimeBooted {
    model_info: Option<ModelInfoRefresh>,
    scheduler: Option<ProxyScheduler>,
}
pub(super) async fn stop_tracked(tasks: &TaskTracker, cancel: &CancellationToken) {
    cancel.cancel();
    tasks.close();
    tasks.wait().await;
}
pub(super) async fn close_opened(opened: OpenDatabase) {
    let OpenDatabase {
        running,
        handle,
        lifecycle,
        ..
    } = opened;
    lifecycle.stop().await;
    running.shutdown().await;
    drop(handle);
}
pub(super) struct DatabaseSetup {
    pub(super) failure_alerts: Arc<DbFailureAlerts>,
    pub(super) agents: Arc<AgentRegistry>,
    pub(super) lookup: Arc<SecretLookup>,
    pub(super) opened: Option<OpenDatabase>,
    pub(super) proxy_state: Arc<ProxyState>,
    pub(super) availability: Arc<Availability>,
    pub(super) store_slot: Arc<OnceLock<Arc<PostgresStore>>>,
}
pub(super) async fn connect_database(
    runner: &Runner<'_>,
    tasks: &TaskTracker,
    health_cancel: &CancellationToken,
    lookup: Arc<SecretLookup>,
    proxy_state: Arc<ProxyState>,
    availability: Arc<Availability>,
    store_slot: Arc<OnceLock<Arc<PostgresStore>>>,
    failure_alerts: Arc<DbFailureAlerts>,
) -> Result<DatabaseSetup, LifespanError> {
    let startup = Arc::clone(&runner.inputs.startup);
    let config = &runner.inputs.config;
    let agents = Arc::new(AgentRegistry::default());
    let opened = match runner
        .database(
            &lookup,
            Arc::clone(&failure_alerts),
            Arc::clone(&proxy_state),
            Arc::clone(&availability),
        )
        .await
    {
        Ok(opened) => opened,
        Err(error) => {
            stop_tracked(tasks, health_cancel).await;
            return Err(error);
        }
    };
    if let Some(database) = &opened {
        let _slot_filled = store_slot.set(Arc::clone(&database.handle.store));
    }
    let migrated = match &opened {
        Some(database) => startup.migrations(&database.handle, config).await,
        None => Ok(()),
    };
    if let Err(error) = migrated {
        stop_tracked(tasks, health_cancel).await;
        if let Some(failed) = opened {
            close_opened(failed).await;
        }
        return Err(LifespanError::from(error));
    }
    if let Some(database) = &opened {
        migrations::run(startup.as_ref(), &database.handle, Arc::clone(&agents)).await;
    }
    Ok(DatabaseSetup {
        failure_alerts,
        agents,
        lookup,
        opened,
        proxy_state,
        availability,
        store_slot,
    })
}
impl Upstream<'_, '_> {
    pub(super) async fn finish(mut self, chat: ChatExecutor) -> Result<Startup, LifespanError> {
        let booted = match self.boot().await {
            Ok(booted) => booted,
            Err(error) => {
                self.cleanup_failed_startup().await;
                return Err(error);
            }
        };
        Ok(Startup {
            started: self.started(booted),
            chat,
        })
    }
    async fn cleanup_failed_startup(&mut self) {
        stop_tracked(&self.tasks, &self.health_cancel).await;
        if let Some(opened) = self.opened.take() {
            close_opened(opened).await;
        }
    }
    async fn boot(&mut self) -> Result<Booted, LifespanError> {
        let startup = self.runner.inputs.startup.as_ref();
        let config = &self.runner.inputs.config;
        let coordination = startup.coordination_settings(config)?;
        let database = self.opened.as_ref().map(|open| &open.handle);
        let redis = select_redis(
            self.runner,
            &coordination,
            database,
            self.lookup.as_ref(),
            &self.redis_factory,
            &self.proxy_logging,
            Arc::clone(&self.router),
            &self.cache_targets,
        )
        .await?;
        let wiring = crate::lifespan::production::redis::redis_wiring(
            config,
            Arc::clone(&self.redis_factory),
        )
        .map_err(|error| {
            LifespanError::from(crate::lifespan::error::StepError::new("boot_cache", error))
        })?;
        let cache = router_boot::boot_cache(CacheBootInputs {
            config,
            secrets: self.secrets.as_ref(),
            environment: &self.runner.inputs.environment,
            usage_redis: redis.usage.as_ref().map(Arc::clone),
            attach: CacheAttachTargets {
                spend_counter: Arc::clone(&self.cache_targets.spend_counter),
                cli_sso: Arc::clone(&self.cache_targets.cli_sso),
                config: Arc::clone(&self.cache_targets.config),
                auth: Arc::clone(&self.cache_targets.auth),
            },
            wiring: Arc::new(wiring),
            router: Arc::clone(&self.router),
            clock: Arc::clone(&self.cache_clock),
        })?;
        transaction_buffer::check_transaction_buffer(&coordination, redis.buffer_presence())?;
        let mock = &config.sections.mock_testing_params;
        warnings::warn_mock_testing(mock, &GATED_MOCK_PARAM_NAMES);
        self.runner.semantic_filter().await?;
        let jwt_handler = startup
            .jwt_auth(&self.auth_cache, config, Arc::clone(&self.agents))
            .await?;
        startup.prompt_injection(config).await?;
        let max_budget = startup.max_budget(config);
        if let Some(handle) = database.filter(|_| max_budget > Decimal::ZERO) {
            startup.proxy_budget(handle, config).await?;
            startup.warm_spend(handle, config, &self.auth_cache).await?;
        }
        warnings::warn_budget_without_db(max_budget, boot::database_presence(database.is_some()));
        let rate = &config.sections.rate_limiter_settings;
        warnings::warn_fail_closed_without_redis(rate.fail_closed, redis.usage_presence());
        let runtime = self.boot_runtime(startup, config, database).await?;
        let tracing = self.runner.tracing().await?;
        let timezones = startup.timezones();
        router_boot::boot_router(router_boot::RouterBootInputs {
            config: &mut self.runner.inputs.config,
            secrets: self.secrets.as_ref(),
            environment: &self.runner.inputs.environment,
            timezones: &timezones,
            cache: &cache,
            handle: self.router.as_ref(),
        })?;
        Ok(Booted {
            redis,
            cache,
            jwt_handler,
            model_info: runtime.model_info,
            scheduler: runtime.scheduler,
            tracing,
        })
    }
    async fn boot_runtime(
        &self,
        startup: &dyn StartupSteps,
        config: &Config,
        database: Option<&DatabaseHandle>,
    ) -> Result<RuntimeBooted, LifespanError> {
        let mut scheduler = None;
        let general_settings = if let Some(handle) = database {
            let jobs = startup.background_jobs().await?;
            scheduler = jobs.map(|registered| registered.scheduler);
            startup.default_team_budgets(handle, config).await?;
            startup.ui_settings(handle, config).await?
        } else {
            startup.general_settings_store(config)
        };
        startup.background_health_checks(database, config).await?;
        startup.adaptive_router_flusher().await?;
        let env = &self.runner.inputs.environment;
        let configured_refresh = startup.router_refresh(config, env).await?;
        let refresh = startup
            .model_info_refresh(ModelInfoRefreshRequest {
                config,
                env,
                refresh: configured_refresh,
                scheduler: scheduler.as_mut(),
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
        Ok(RuntimeBooted {
            model_info,
            scheduler,
        })
    }
    fn started(self, booted: Booted) -> Started {
        let (database, running, lifecycle) = match self.opened {
            Some(open) => (Some(open.handle), Some(open.running), Some(open.lifecycle)),
            None => (None, None, None),
        };
        Started {
            database,
            model_info: booted.model_info,
            tracing: booted.tracing,
            prometheus_directory: self.prometheus_directory,
            auth_cache: self.auth_cache,
            proxy_logging: self.proxy_logging,
            callbacks: self.callbacks,
            plugins: self.plugins,
            credentials: self.credentials,
            jwt_signer: self.jwt_signer,
            prompts: self.prompts,
            python_hooks: self.python_hooks,
            prometheus_registry: self.prometheus_registry,
            failure_alerts: self.failure_alerts,
            store_slot: self.store_slot,
            availability: self.availability,
            spend_counter_cache: self.spend_counter_cache,
            cli_sso_cache: self.cli_sso_cache,
            redis_factory: self.redis_factory,
            sync_values: self.sync_values,
            secrets: self.secrets,
            environment: self.environment,
            running,
            lifecycle,
            proxy_state: self.proxy_state,
            agents: self.agents,
            jwt_handler: booted.jwt_handler,
            tasks: self.tasks,
            health_cancel: self.health_cancel,
            usage_redis: booted.redis.usage,
            buffer_redis: booted.redis.buffer,
            scheduler: booted.scheduler,
            shutdown: self.shutdown_state,
            in_flight: self.in_flight,
            gateway_requests: Arc::new(GatewayRequestAccumulator::default()),
            cache_writes: Arc::clone(&booted.cache.cache_writes),
            cache: booted.cache.runtime,
            router: self.router,
            deployment_sync: None,
            spend_producer: Arc::new(OnceLock::new()),
            spend_runtime: Arc::new(OnceLock::new()),
            billing_registry: None,
            shutdown_environment: shutdown_environment(&self.runner.inputs.environment),
        }
    }
}

fn shutdown_environment(env: &Env) -> Env {
    [
        "SCHEDULED_JOB_SHUTDOWN_FINISH_TIMEOUT_SECONDS",
        "SCHEDULED_JOB_SHUTDOWN_CANCEL_TIMEOUT_SECONDS",
    ]
    .into_iter()
    .filter_map(|key| env.get(key).map(|value| (key.to_owned(), value.clone())))
    .collect()
}
