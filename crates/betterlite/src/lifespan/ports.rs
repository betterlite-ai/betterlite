use std::collections::BTreeMap;
use std::error::Error;
use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_server::server::chat_setup::chat_executor;
use betterlite_server::server::error::ChatSetupError;
use betterlite_server::server::{self, ServerError};
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_ops::coord_redis_boot::settings::CoordinationGeneralSettings;
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};
use rust_decimal::Decimal;
use thiserror::Error;

use crate::job_scheduler::BoxFuture;
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::initialize::CliModelConfig;
use crate::verbose_levels::LevelPlan;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupStep {
    Migrations,
    ProxyBudget,
    WarmSpend,
    PromptInjection,
    BackgroundJobs,
    DefaultTeamBudgets,
    UiSettings,
    BackgroundHealthChecks,
    AdaptiveRouterFlusher,
    RoiScheduledSync,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownStep {
    RemoveModelInfoJob,
    PauseScheduledJobs,
    StartShutdown,
    WaitForDrain,
    StopTokenRefresh,
    StopHealthWatchdog,
    StopViewSetup,
    DrainSpendProducer,
    StopInFlightJobs,
    FlushSpendCounters,
    DrainSpendLogs,
    StopConfigSync,
    StopAuthInvalidation,
    DeregisterHeartbeat,
    FlushGatewayRequests,
    DisconnectDatabase,
    DrainPostCallRedisBatches,
    DisconnectResponseCache,
    CloseJwtHandler,
    CloseWriterClient,
    BillingMetricsShutdown,
}

impl ShutdownStep {
    #[must_use]
    pub const fn tolerated_message(self) -> Option<&'static str> {
        match self {
            Self::StopTokenRefresh => Some("Error stopping token refresh task"),
            Self::StopHealthWatchdog => Some("Error stopping DB health watchdog task"),
            Self::StopViewSetup => Some("Error stopping the spend view setup task"),
            Self::StopInFlightJobs => Some("Error stopping in-flight scheduled jobs"),
            Self::FlushSpendCounters => Some("Error flushing spend counters on shutdown"),
            Self::DrainSpendLogs => Some("Error flushing spend logs queue on shutdown"),
            Self::RemoveModelInfoJob
            | Self::PauseScheduledJobs
            | Self::StartShutdown
            | Self::WaitForDrain
            | Self::DrainSpendProducer
            | Self::StopConfigSync
            | Self::StopAuthInvalidation
            | Self::DeregisterHeartbeat
            | Self::FlushGatewayRequests
            | Self::DisconnectDatabase
            | Self::DrainPostCallRedisBatches
            | Self::DisconnectResponseCache
            | Self::CloseJwtHandler
            | Self::CloseWriterClient
            | Self::BillingMetricsShutdown => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentGrantMigration {
    pub rewritten: usize,
    pub missed: usize,
}

#[derive(Debug, Error)]
#[error("{step} failed: {source}")]
pub struct StepError {
    pub step: &'static str,
    #[source]
    pub source: Box<dyn Error + Send + Sync>,
}

impl StepError {
    #[must_use]
    pub fn new<S>(step: &'static str, source: S) -> Self
    where
        S: Error + Send + Sync + 'static,
    {
        Self {
            step,
            source: Box::new(source),
        }
    }
}

#[derive(Debug, Error)]
pub enum ServeError {
    #[error("the deployment picker could not be seeded from the OS")]
    Random,
    #[error(transparent)]
    ChatSetup(#[from] ChatSetupError),
    #[error(transparent)]
    Server(#[from] ServerError),
}

pub trait TracingSession: Send + Sync {
    fn close(&self) -> BoxFuture<'_, Result<(), StepError>>;
}

pub trait StartupSteps: Send + Sync {
    fn apply_verbose_levels(&self, plan: LevelPlan);
    fn coordination_settings(&self) -> CoordinationGeneralSettings;
    fn max_budget(&self) -> Decimal;
    fn database_setup(&self) -> BoxFuture<'_, Result<bool, StepError>>;
    fn password_migration(&self) -> BoxFuture<'_, Result<String, StepError>>;
    fn agent_grant_migration(&self) -> BoxFuture<'_, Result<AgentGrantMigration, StepError>>;
    fn select_usage_redis(&self) -> BoxFuture<'_, Result<bool, StepError>>;
    fn build_buffer_redis(&self) -> BoxFuture<'_, Result<bool, StepError>>;
    fn jwt_auth<'cache>(
        &'cache self,
        cache: &'cache Arc<GatewayAuthCache>,
    ) -> BoxFuture<'cache, Result<(), StepError>>;
    fn install_cli_model<'model>(
        &'model self,
        model: &'model CliModelConfig,
    ) -> BoxFuture<'model, Result<(), StepError>>;
    fn model_info_refresh(&self) -> BoxFuture<'_, Result<bool, StepError>>;
    fn start_tracing(&self) -> BoxFuture<'_, Result<Option<Box<dyn TracingSession>>, StepError>>;
    fn run(&self, step: StartupStep) -> BoxFuture<'_, Result<(), StepError>>;
}

pub trait ShutdownSteps: Send + Sync {
    fn run(&self, step: ShutdownStep) -> BoxFuture<'_, Result<(), StepError>>;
    fn flush_langfuse(&self) -> BoxFuture<'_, Result<Option<bool>, StepError>>;
}

#[derive(Clone, Copy)]
pub struct ServeAddress<'serve> {
    pub host: &'serve str,
    pub port: u16,
}

pub trait ProxyServe: Send + Sync {
    fn run<'serve>(
        &'serve self,
        config: Config,
        environment: &'serve BTreeMap<String, String>,
        address: ServeAddress<'serve>,
        python_hooks: Arc<PythonHooks>,
    ) -> BoxFuture<'serve, Result<(), ServeError>>;
}

pub struct RealProxyServe;

impl ProxyServe for RealProxyServe {
    #[cfg_attr(test, mutants::skip)]
    fn run<'serve>(
        &'serve self,
        config: Config,
        environment: &'serve BTreeMap<String, String>,
        address: ServeAddress<'serve>,
        python_hooks: Arc<PythonHooks>,
    ) -> BoxFuture<'serve, Result<(), ServeError>> {
        Box::pin(async move {
            let random = StdRng::try_from_rng(&mut SysRng).map_err(|_error| ServeError::Random)?;
            let chat = chat_executor(&config, environment, random)?;
            server::run(config, chat, address.host, address.port, python_hooks).await?;
            Ok(())
        })
    }
}
