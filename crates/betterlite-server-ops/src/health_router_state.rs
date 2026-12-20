use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use betterlite_config::sections::model_visibility::Settings as ListingSettings;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::cooldown_decisions::failure::{
    ErrorStatus, FailureClass, FailureFacts, Seconds,
};
use betterlite_router::cooldown_policy::direct::{SendLookup, SetCooldown};
use betterlite_router::cooldown_policy::error::CooldownPolicyError;
use betterlite_router::cooldown_policy::service::CooldownCall;
use betterlite_router::cooldown_state::health::{DeploymentHealthCache, HealthSnapshotError};
use betterlite_router::cooldown_state::settings::Settings as RouterSettings;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_router::router_observations::counter::{CounterError, CounterSink};
use betterlite_router::router_observations::keys::{ROUTER_COUNTER_TTL, outcome_keys};
use betterlite_router::routing_value_store::Clock;

use betterlite_server_management::health_cycle::endpoints::endpoint_id;
use betterlite_server_management::health_cycle::ports::ProbeFailure;
use betterlite_server_management::health_cycle::state::build_deployment_health_states;

// the status LiteLLM answers when neither the live exception nor the stored row carries one
const DEFAULT_STATUS: u16 = 500;

// the pieces of the router _write_health_state_to_router_cache reads, injected so a test can record each write
pub struct RouterState<'router> {
    pub settings: &'router RouterSettings,
    pub health_states: &'router DeploymentHealthCache,
    pub counters: &'router dyn CounterSink,
    pub cooldowns: &'router dyn SetCooldown,
    pub lookup: &'router CatalogLookup<'router>,
    pub clock: Clock,
}

// the Send pieces one health write holds across its awaits, detached from RouterState's non-Sync catalog provider
struct SendRouter<'router> {
    settings: &'router RouterSettings,
    health_states: &'router DeploymentHealthCache,
    counters: &'router dyn CounterSink,
    cooldowns: &'router dyn SetCooldown,
    lookup: SendLookup<'router>,
    clock: Clock,
}

#[derive(Debug, thiserror::Error)]
pub enum HealthStateError {
    #[error("the deployment health states could not be stored: {0}")]
    States(#[source] HealthSnapshotError),
    #[error("the failure of deployment {deployment_id} could not be counted: {source}")]
    Counter {
        deployment_id: String,
        #[source]
        source: Box<CounterError>,
    },
    #[error("the cooldown of deployment {deployment_id} could not be set: {source}")]
    Cooldown {
        deployment_id: String,
        #[source]
        source: Box<CooldownPolicyError>,
    },
}

// _get_endpoint_exception_status: the live exception's status first, then the integer a shared-cache reader kept
#[must_use]
pub fn exception_status(endpoint: &JsonObject, exceptions: &BTreeMap<String, ProbeFailure>) -> u16 {
    let Some(model_id) = endpoint_id(endpoint) else {
        return stored_status(endpoint);
    };
    exceptions
        .get(model_id)
        .map_or_else(|| stored_status(endpoint), |failure| failure.status_code)
}

// endpoint.get("exception_status", 500): the shared-cache row's integer, else LiteLLM's 500
fn stored_status(endpoint: &JsonObject) -> u16 {
    let Some(Json::Number(raw)) = endpoint.get("exception_status") else {
        return DEFAULT_STATUS;
    };
    let Some(code) = raw.as_u64() else {
        return DEFAULT_STATUS;
    };
    u16::try_from(code).unwrap_or(DEFAULT_STATUS)
}

// _write_health_state_to_router_cache: detach the Send fields first, then warn on failure and carry on
pub fn write_health_state<'state>(
    router: Option<&'state RouterState<'state>>,
    listing: ListingSettings,
    healthy: &'state [JsonObject],
    unhealthy: &'state [JsonObject],
    exceptions: &'state BTreeMap<String, ProbeFailure>,
) -> impl Future<Output = ()> + Send + 'state {
    let send_router = router.map(|state| SendRouter {
        settings: state.settings,
        health_states: state.health_states,
        counters: state.counters,
        cooldowns: state.cooldowns,
        lookup: SendLookup {
            catalog: state.lookup.catalog,
            model_group_alias: state.lookup.model_group_alias,
            routing_groups: state.lookup.routing_groups,
        },
        clock: Arc::clone(&state.clock),
    });
    async move {
        let Some(router_state) = send_router else {
            return;
        };
        if let Err(error) = publish(&router_state, listing, healthy, unhealthy, exceptions).await {
            tracing::warn!("Failed to write health state to router cache: {error}");
        }
    }
}

async fn publish(
    router: &SendRouter<'_>,
    listing: ListingSettings,
    healthy: &[JsonObject],
    unhealthy: &[JsonObject],
    exceptions: &BTreeMap<String, ProbeFailure>,
) -> Result<(), HealthStateError> {
    let routing = router.settings.enable_health_check_routing;
    if !routing && !listing.model_list_healthy_only {
        return Ok(());
    }
    let states = build_deployment_health_states(
        healthy,
        &effective_unhealthy(router, unhealthy, exceptions),
        &router.clock,
    );
    if !states.is_empty() {
        // set_deployment_health_states swallows its own failure: the update is dropped and the cycle goes on
        if let Err(error) = router.health_states.set_states(&states) {
            let state_error = HealthStateError::States(error);
            tracing::warn!("Failed to write health state to router cache: {state_error}");
        }
        let up = states.values().filter(|state| state.is_healthy).count();
        let down = states.values().filter(|state| !state.is_healthy).count();
        tracing::debug!("health_check_routing_state_updated healthy={up} unhealthy={down}");
    }
    if !routing {
        return Ok(());
    }
    cool_failures(router, unhealthy, exceptions).await
}

// the state a shared-cache row keeps is its exception_status integer, so the transient filter still sees it
fn effective_unhealthy(
    router: &SendRouter<'_>,
    unhealthy: &[JsonObject],
    exceptions: &BTreeMap<String, ProbeFailure>,
) -> Vec<JsonObject> {
    let mut effective = Vec::with_capacity(unhealthy.len());
    for endpoint in unhealthy {
        let status = exception_status(endpoint, exceptions);
        if router.settings.ignore_transient_errors && (status == 429 || status == 408) {
            continue;
        }
        effective.push(endpoint.clone());
    }
    effective
}

// health check routing's bookkeeping: one failure for this minute, then the cooldown policy over it
async fn cool_failures(
    router: &SendRouter<'_>,
    unhealthy: &[JsonObject],
    exceptions: &BTreeMap<String, ProbeFailure>,
) -> Result<(), HealthStateError> {
    for endpoint in unhealthy {
        let Some(model_id) = endpoint_id(endpoint) else {
            continue;
        };
        let Some(failure) = exceptions.get(model_id) else {
            continue;
        };
        let status = failure.status_code;
        if router.settings.ignore_transient_errors && (status == 429 || status == 408) {
            continue;
        }
        let _cooled = record_probe_failure(router, model_id, failure).await?;
    }
    Ok(())
}

// a probe carries only a status, not the exception class, so the facts name Unclassified
async fn record_probe_failure(
    router: &SendRouter<'_>,
    model_id: &str,
    failure: &ProbeFailure,
) -> Result<bool, HealthStateError> {
    let keys = outcome_keys(model_id);
    router
        .counters
        .increment(&keys.failures, 1, ROUTER_COUNTER_TTL)
        .map_err(|source| HealthStateError::Counter {
            deployment_id: model_id.to_owned(),
            source: Box::new(source),
        })?;
    let status = failure.status_code;
    let facts = FailureFacts {
        class: FailureClass::Unclassified,
        status: ErrorStatus::Code(i64::from(status)),
        advisor_orchestration: false,
        background_response_cost_poll: false,
        wrapped_exception: None,
        caller_timeout: None,
    };
    let call = CooldownCall {
        deployment_id: model_id,
        failure: &facts,
        exception: &failure.message,
        time_to_cooldown: Some(Seconds(router.settings.default_cooldown_time)),
        requested_model_group: None,
    };
    router
        .lookup
        .set_cooldown(router.cooldowns, &call)
        .await
        .map_err(|source| HealthStateError::Cooldown {
            deployment_id: model_id.to_owned(),
            source: Box::new(source),
        })
}

mod tests;
