#![allow(
    clippy::disallowed_types,
    reason = "Started's spend slots stay empty until the spend runtime fills them"
)]

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::jwt_claims::handler::JwtHandler;
use betterlite_server::state::shared::{SharedCli, SharedRedis};
use betterlite_server_management::audit::service::AuditService;
use betterlite_server_ops::server_registries::mcp::McpRegistry;
use tokio::sync::Mutex as AsyncMutex;

use super::first::First;
use super::loading::Loaded;
use super::redis::RedisSelection;
use super::shared::Shared;
use crate::background_jobs::ModelInfoRefresh;
use crate::background_jobs::ports::WorkerHeartbeat;
use crate::db_config_overlay::environ::Workers;
use crate::deployment_sync::DeploymentSync;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::ProxyScheduler;
use crate::lifespan::ports::{Env, TraceStart};
use crate::lifespan::started::config_sync::ConfigSync;
use crate::lifespan::started::model_sync::ModelSync;
use crate::lifespan::started::{Started, StopParts};
use crate::proxy_state::ProxyStateVariable;
use crate::startup_checks::database_steps::OpenDatabase;

const SHUTDOWN_VARIABLES: [&str; 2] = [
    "SCHEDULED_JOB_SHUTDOWN_FINISH_TIMEOUT_SECONDS",
    "SCHEDULED_JOB_SHUTDOWN_CANCEL_TIMEOUT_SECONDS",
];

// what start hands to stop: the audit service and the steps after the database
pub(super) struct Ending {
    pub(super) audit: Arc<AuditService>,
    pub(super) heartbeat: Option<Arc<dyn WorkerHeartbeat>>,
    pub(super) model_info: Option<ModelInfoRefresh>,
    pub(super) scheduler: Option<Arc<AsyncMutex<ProxyScheduler>>>,
    pub(super) tracing: Option<TraceStart>,
    pub(super) jwt_handler: JwtHandler,
    pub(super) deployment_sync: Arc<DeploymentSync>,
    pub(super) config_workers: Arc<Workers>,
}

pub(super) struct Booted {
    pub(super) loaded: Loaded,
    pub(super) redis: RedisSelection,
    pub(super) database: Option<DatabaseHandle>,
    pub(super) stop: StopParts,
    pub(super) agents: Arc<AgentRegistry>,
    pub(super) mcp: Arc<McpRegistry>,
    pub(super) config_sync: ConfigSync,
    pub(super) model_sync: ModelSync,
    pub(super) cli: SharedCli,
}

pub(super) fn stop_parts(
    first: &First,
    opened: Option<OpenDatabase>,
    ending: Ending,
    prometheus_directory: Option<PathBuf>,
    environment: &Env,
) -> (Option<DatabaseHandle>, StopParts) {
    let (database, running, lifecycle) = match opened {
        Some(open) => (Some(open.handle), Some(open.running), Some(open.lifecycle)),
        None => (None, None, None),
    };
    let kept = SHUTDOWN_VARIABLES
        .into_iter()
        .filter_map(|key| {
            environment
                .get(key)
                .map(|value| (key.to_owned(), value.clone()))
        })
        .collect();
    let stop = StopParts {
        audit: ending.audit,
        running,
        lifecycle,
        scheduler: ending.scheduler,
        heartbeat: ending.heartbeat,
        model_info: ending.model_info,
        tracing: ending.tracing,
        jwt_handler: ending.jwt_handler,
        health_cancel: first.health_cancel.clone(),
        deployment_sync: Some(ending.deployment_sync),
        config_workers: ending.config_workers,
        billing_registry: None,
        prometheus_directory,
        environment: kept,
    };
    (database, stop)
}

#[expect(clippy::too_many_lines, reason = "one line per Started field")]
pub(super) fn started(first: &First, shared: Shared, booted: Booted) -> Started {
    let redis = Arc::new(SharedRedis {
        factory: Arc::clone(&shared.redis_factory),
        usage: booted.redis.usage.clone(),
        buffer: booted.redis.buffer.clone(),
    });
    let proxy_state = Arc::clone(&first.proxy_state);
    let stop = booted.stop;
    let trace_receiver = stop
        .tracing
        .as_ref()
        .map(|trace| Arc::clone(&trace.receiver));
    Started {
        trace_receiver,
        tasks: first.tasks.clone(),
        store_slot: Arc::clone(&first.store_slot),
        reader_slot: Arc::clone(&first.reader_slot),
        availability: Arc::clone(&first.availability),
        failure_alerts: Arc::clone(&first.failure_alerts),
        proxy_state: Arc::clone(&first.proxy_state),
        spend_logs_row_count: Arc::new(move || {
            proxy_state.get_proxy_state_variable(ProxyStateVariable::SpendLogsRowCount)
        }),
        database: booted.database,
        redis,
        redis_factory: shared.redis_factory,
        usage_redis: booted.redis.usage,
        buffer_redis: booted.redis.buffer,
        auth_cache: shared.auth_cache,
        cache: booted.loaded.cache.runtime,
        cache_writes: booted.loaded.cache.cache_writes,
        spend_counter_cache: Arc::clone(&first.spend_counter_cache),
        cli_sso_cache: Arc::clone(&first.cli_sso_cache),
        secrets: shared.secrets,
        environment: shared.environment,
        router: shared.router,
        strategies: booted.loaded.cache.strategies,
        callbacks: shared.callbacks,
        proxy_logging: shared.proxy_logging,
        guardrail_runtime: booted.loaded.guardrails.runtime,
        router_guardrails: Arc::new(booted.loaded.guardrails.router_list),
        guardrail_classes: booted.loaded.guardrails.classes,
        policy_registry: Arc::clone(&booted.loaded.guardrails.policies.policies),
        attachment_registry: Arc::clone(&booted.loaded.guardrails.policies.attachments),
        policies: booted.loaded.guardrails.policies,
        tool_policies: booted.loaded.guardrails.tool_policies,
        prompts: booted.loaded.prompts.registry,
        agents: booted.agents,
        mcp_registry: booted.mcp,
        vector_stores: Arc::clone(&booted.config_sync.object_sync.vector_stores),
        plugins: shared.plugins,
        credentials: shared.credentials,
        jwt_signer: shared.jwt_signer,
        python_hooks: shared.python_hooks,
        legacy_providers: shared.legacy_providers,
        gateway_requests: shared.gateway_requests,
        proxy_config: booted.loaded.proxy_config,
        config_sync: booted.config_sync,
        periodic_reloads: shared.reloads,
        model_sync: booted.model_sync,
        cli: booted.cli,
        model_reconcile_lock: shared.model_reconcile_lock,
        vantage_loggers: shared.vantage_loggers,
        tool_calls: shared.tool_calls,
        prometheus_registry: shared.prometheus_registry,
        shutdown: shared.shutdown,
        in_flight: shared.in_flight,
        spend_producer: Arc::new(OnceLock::new()),
        spend_runtime: Arc::clone(&first.spend_runtime),
        cleanup_scheduler: Arc::clone(&booted.loaded.values.cleanup_scheduler),
        roi: shared.roi,
        stop,
    }
}
