#![allow(
    clippy::disallowed_types,
    reason = "Started's spend slots stay empty until the spend runtime fills them"
)]

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::jwt_claims::handler::JwtHandler;
use betterlite_server_management::audit::service::AuditService;

use super::first::First;
use super::loading::Loaded;
use super::redis::RedisSelection;
use super::shared::Shared;
use crate::background_jobs::ModelInfoRefresh;
use crate::deployment_sync::DeploymentSync;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::ProxyScheduler;
use crate::lifespan::ports::{Env, TracingSession};
use crate::lifespan::started::config_sync::ConfigSync;
use crate::lifespan::started::model_sync::ModelSync;
use crate::lifespan::started::{Started, StopParts};
use crate::startup_checks::database_steps::OpenDatabase;

const SHUTDOWN_VARIABLES: [&str; 2] = [
    "SCHEDULED_JOB_SHUTDOWN_FINISH_TIMEOUT_SECONDS",
    "SCHEDULED_JOB_SHUTDOWN_CANCEL_TIMEOUT_SECONDS",
];

// what start hands to stop: the audit service and the steps after the database
pub(super) struct Ending {
    pub(super) audit: Arc<AuditService>,
    pub(super) model_info: Option<ModelInfoRefresh>,
    pub(super) scheduler: Option<ProxyScheduler>,
    pub(super) tracing: Option<Box<dyn TracingSession>>,
    pub(super) jwt_handler: JwtHandler,
    pub(super) deployment_sync: Arc<DeploymentSync>,
}

pub(super) struct Booted {
    pub(super) loaded: Loaded,
    pub(super) redis: RedisSelection,
    pub(super) database: Option<DatabaseHandle>,
    pub(super) stop: StopParts,
    pub(super) agents: Arc<AgentRegistry>,
    pub(super) config_sync: ConfigSync,
    pub(super) model_sync: ModelSync,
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
        model_info: ending.model_info,
        tracing: ending.tracing,
        jwt_handler: ending.jwt_handler,
        health_cancel: first.health_cancel.clone(),
        deployment_sync: Some(ending.deployment_sync),
        billing_registry: None,
        prometheus_directory,
        environment: kept,
    };
    (database, stop)
}

// Values already named by Shared move directly into Started. The remaining fields come from earlier and later steps.
macro_rules! from_shared {
    ($shared:ident [$($name:ident),+], $($field:ident: $value:expr,)+) => {
        Started {
            $($name: $shared.$name,)+
            $($field: $value,)+
        }
    };
}

pub(super) fn started(first: &First, shared: Shared, booted: Booted) -> Started {
    let guards = booted.loaded.guardrails;
    from_shared! {
        shared [
            redis_factory, auth_cache, secrets, environment, router, callbacks, proxy_logging,
            plugins, credentials, jwt_signer, python_hooks, gateway_requests, model_reconcile_lock,
            vantage_loggers, prometheus_registry, shutdown, in_flight
        ],
        guardrail_runtime: guards.runtime,
        router_guardrails: guards.router_list,
        guardrail_classes: guards.classes,
        policy_registry: Arc::clone(&guards.policies.policies),
        attachment_registry: Arc::clone(&guards.policies.attachments),
        policies: guards.policies,
        tool_policies: guards.tool_policies,
        tasks: first.tasks.clone(),
        store_slot: Arc::clone(&first.store_slot),
        availability: Arc::clone(&first.availability),
        failure_alerts: Arc::clone(&first.failure_alerts),
        proxy_state: Arc::clone(&first.proxy_state),
        database: booted.database,
        usage_redis: booted.redis.usage,
        buffer_redis: booted.redis.buffer,
        cache: booted.loaded.cache.runtime,
        cache_writes: booted.loaded.cache.cache_writes,
        spend_counter_cache: Arc::clone(&first.spend_counter_cache),
        cli_sso_cache: Arc::clone(&first.cli_sso_cache),
        prompts: booted.loaded.prompts.registry,
        agents: booted.agents,
        proxy_config: booted.loaded.proxy_config,
        config_sync: booted.config_sync,
        periodic_reloads: shared.reloads,
        model_sync: booted.model_sync,
        spend_producer: Arc::new(OnceLock::new()),
        spend_runtime: Arc::new(OnceLock::new()),
        stop: booted.stop,
    }
}
