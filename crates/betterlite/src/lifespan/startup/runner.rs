use super::redis::{RedisSelection, select_redis};
use super::{Runner, Started, boot};
use crate::background_jobs::ModelInfoRefresh;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::error::LifespanError;
use crate::lifespan::ports::{StartupSteps, TracingSession};
use crate::startup_checks::database_steps::OpenDatabase;
use crate::startup_checks::{transaction_buffer, warnings};
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::jwt_claims::handler::JwtHandler;
use betterlite_cache::write_completion::tracker::CacheWriteTracker;
use betterlite_config::types::Config;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::health_readiness::shutdown_state::{InFlightCounter, ShutdownState};
use betterlite_server::messages_call::steps::GATED_MOCK_PARAM_NAMES;
use betterlite_server::state::auth_key_lookup::failure_hook::DbFailureAlerts;
use rust_decimal::Decimal;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
pub(super) struct Upstream<'upstream, 'inputs> {
    pub(super) runner: &'upstream Runner<'inputs>,
    pub(super) prometheus_directory: Option<PathBuf>,
    pub(super) auth_cache: Arc<GatewayAuthCache>,
    pub(super) failure_alerts: Arc<DbFailureAlerts>,
    pub(super) agents: Arc<AgentRegistry>,
    pub(super) lookup: &'upstream SecretLookup,
    pub(super) opened: Option<OpenDatabase>,
}
struct ZeroInFlight;
impl InFlightCounter for ZeroInFlight {
    fn in_flight_requests(&self) -> u64 {
        0_u64
    }
}
struct Booted {
    redis: RedisSelection,
    jwt_handler: JwtHandler,
    model_info: Option<ModelInfoRefresh>,
    tracing: Option<Box<dyn TracingSession>>,
    cache_writes: CacheWriteTracker,
}
impl Upstream<'_, '_> {
    pub(super) async fn finish(self) -> Result<Started, LifespanError> {
        let config = &self.runner.inputs.config;
        let timeout = config.sections.health_readiness.graceful_shutdown_timeout;
        let booted = self.boot().await?;
        Ok(self.started(timeout, booted))
    }
    async fn boot(&self) -> Result<Booted, LifespanError> {
        let startup = self.runner.inputs.startup.as_ref();
        let config = &self.runner.inputs.config;
        let coordination = startup.coordination_settings(config)?;
        let database = self.opened.as_ref().map(|open| &open.handle);
        let redis = select_redis(self.runner, &coordination, database, self.lookup).await?;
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
            startup.warm_spend(handle, config).await?;
        }
        warnings::warn_budget_without_db(max_budget, boot::database_presence(database.is_some()));
        let rate = &config.sections.rate_limiter_settings;
        warnings::warn_fail_closed_without_redis(rate.fail_closed, redis.usage_presence());
        let model_info = self.boot_runtime(startup, config, database).await?;
        let tracing = self.runner.tracing().await?;
        let cache_writes = CacheWriteTracker {
            tasks: TaskTracker::new(),
            cancellation: CancellationToken::new(),
        };
        Ok(Booted {
            redis,
            jwt_handler,
            model_info,
            tracing,
            cache_writes,
        })
    }
    async fn boot_runtime(
        &self,
        startup: &dyn StartupSteps,
        config: &Config,
        database: Option<&DatabaseHandle>,
    ) -> Result<Option<ModelInfoRefresh>, LifespanError> {
        if let Some(handle) = database {
            startup.default_team_budgets(handle, config).await?;
            startup.ui_settings(handle, config).await?;
        }
        startup.background_health_checks(database, config).await?;
        startup.adaptive_router_flusher().await?;
        let env = &self.runner.inputs.environment;
        let refresh = startup.model_info_refresh(config, env).await?;
        let model_info = match refresh {
            ModelInfoRefresh::Disabled => None,
            other @ (ModelInfoRefresh::Proxy | ModelInfoRefresh::Private(_)) => Some(other),
        };
        if let Some(handle) = database {
            startup.roi_scheduled_sync(handle, config).await?;
        }
        Ok(model_info)
    }
    fn started(self, timeout: Duration, booted: Booted) -> Started {
        let (database_handle, running, lifecycle, proxy_state) = match self.opened {
            Some(open) => (
                Some(open.handle),
                Some(open.running),
                Some(open.lifecycle),
                Some(open.state),
            ),
            None => (None, None, None, None),
        };
        Started {
            database: database_handle.is_some(),
            model_info: booted.model_info,
            tracing: booted.tracing,
            prometheus_directory: self.prometheus_directory,
            auth_cache: self.auth_cache,
            failure_alerts: self.failure_alerts,
            database_handle,
            running,
            lifecycle,
            proxy_state,
            agents: self.agents,
            jwt_handler: Some(booted.jwt_handler),
            usage_redis: booted.redis.usage,
            buffer_redis: booted.redis.buffer,
            scheduler: None,
            shutdown_state: Arc::new(ShutdownState::new(Arc::new(ZeroInFlight), timeout)),
            gateway_requests: Arc::new(GatewayRequestAccumulator::default()),
            cache_writes: booted.cache_writes,
            cache_runtime: None,
            deployment_sync: None,
            spend_producer: None,
            spend_runtime: None,
            billing_registry: None,
            environment: self.runner.inputs.environment.clone(),
        }
    }
}
