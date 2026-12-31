use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use betterlite_config::sections::fallback_plans;
use betterlite_config::sections::fallback_plans::chains::FallbackChainEntry;
use betterlite_config::sections::routing_timeouts::Settings as TimeoutSettings;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_router::cooldown_decisions::failure::Seconds as CooldownSeconds;
use betterlite_router::deployment_clients::clients::{CachedClients, ClientClock};
use betterlite_router::retry_policy::backoff::BackoffSettings;
use betterlite_router::retry_policy::policy::{RetryPolicies, RetryPolicy};
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::routing_timeouts::global::GlobalRequestTimeout;
use betterlite_router::routing_timeouts::plan::{
    RouterTimeoutSources, RouterTimeouts, resolve_router_timeouts,
};
use betterlite_router::routing_timeouts::seconds::Seconds as TimeoutSeconds;
use betterlite_router_ports::call_ports::deployments::DeploymentsConfig;
use betterlite_router_ports::call_ports::messages_attempt::MessagesConfig;
use betterlite_router_ports::completion_ports::clients::ClientsConfig;
use betterlite_router_ports::completion_ports::fallbacks::FallbacksConfig;
use betterlite_router_ports::completion_ports::routing::RoutingConfig;
use betterlite_router_ports::completion_ports::strategy_switch::StrategySwitch;
use betterlite_router_ports::router_source::CallSource;
use betterlite_sdk::router_completion::RouterSettings;

use super::super::BuildError;
use super::Wiring;

#[cfg_attr(test, mutants::skip)]
pub(super) fn plans_of(
    config: &Config,
    settings: &RouterSettings,
) -> Result<fallback_plans::Settings, BuildError> {
    let mut plans = config.sections.fallback_plans.clone();
    plans.fallbacks = chains_of(&settings.fallbacks)?;
    plans.context_window_fallbacks = chains_of(&settings.context_window_fallbacks)?;
    plans.content_policy_fallbacks = chains_of(&settings.content_policy_fallbacks)?;
    plans.expose_router_debug_in_errors = settings.expose_router_debug_in_errors;
    Ok(plans)
}

#[cfg_attr(test, mutants::skip)]
fn chains_of(value: &Json) -> Result<Vec<FallbackChainEntry>, BuildError> {
    if matches!(value, Json::Null) {
        return Ok(Vec::new());
    }
    let text =
        serde_json::to_string(value).map_err(|source| BuildError::Chains(Box::new(source)))?;
    serde_json::from_str(&text).map_err(|source| BuildError::Chains(Box::new(source)))
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn resolve_timeouts(section: &TimeoutSettings) -> Result<RouterTimeouts, BuildError> {
    let global = GlobalRequestTimeout {
        seconds: TimeoutSeconds::new("litellm_settings.request_timeout", section.global.seconds)
            .map_err(|source| BuildError::Timeout(Box::new(source)))?,
        explicitly_set: section.global.explicitly_set,
    };
    let sources = RouterTimeoutSources {
        timeout: optional_timeout("router_settings.timeout", section.router.timeout)?,
        stream_timeout: optional_timeout(
            "router_settings.stream_timeout",
            section.router.stream_timeout,
        )?,
        default_stream_timeout: optional_timeout(
            "router_settings.default_litellm_params.stream_timeout",
            section.router.default_stream_timeout,
        )?,
    };
    Ok(resolve_router_timeouts(&sources, global))
}

#[cfg_attr(test, mutants::skip)]
fn optional_timeout(field: &str, value: Option<f64>) -> Result<Option<TimeoutSeconds>, BuildError> {
    value
        .map(|seconds| TimeoutSeconds::new(field, seconds))
        .transpose()
        .map_err(|source| BuildError::Timeout(Box::new(source)))
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn fallbacks_config(
    config: &Config,
    retry_policy: Option<RetryPolicy>,
    services: &Arc<dyn RouteServices>,
    timeouts: RouterTimeouts,
    calls: CallSource,
) -> FallbacksConfig {
    let sections = &config.sections;
    let retry = &sections.retry_policy;
    FallbacksConfig {
        calls,
        policies: RetryPolicies {
            global: retry_policy,
            model_group: BTreeMap::new(),
        },
        num_retries: retry.num_retries,
        backoff: BackoffSettings {
            initial_retry_delay: retry.initial_retry_delay,
            max_retry_delay: retry.max_retry_delay,
            jitter: retry.jitter,
            min_timeout: retry.retry_after,
        },
        timeouts,
        max_fallbacks: sections.fallback_plans.max_fallbacks,
        access: None,
        budget: None,
        services: Arc::clone(services),
        observers: Vec::new(),
    }
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn routing_config(wiring: &Wiring) -> RoutingConfig {
    let plans = &wiring.plans;
    RoutingConfig {
        switch: StrategySwitch::default(),
        services: Arc::clone(&wiring.backing.services),
        limits: Arc::clone(&wiring.state.limits),
        params: Arc::clone(&wiring.state.params),
        strategy: wiring.strategy,
        enable_pre_call_checks: wiring
            .config
            .sections
            .static_eligibility
            .enable_pre_call_checks,
        drop_params: wiring.config.sections.drop_params.policy.global_drop_params,
        checks: Vec::new(),
        cooldown: Arc::clone(&wiring.backing.cooldown),
        cooldown_time: CooldownSeconds(wiring.config.sections.cooldown_decisions.cooldown_time),
        content_policy_fallbacks: wiring.settings.content_policy_fallbacks.clone(),
        fallback_groups: fallback_groups(&plans.fallbacks),
        tool_calls: Arc::clone(&wiring.state.tool_calls),
        tokens: Arc::clone(&wiring.state.tokens),
    }
}

#[cfg_attr(test, mutants::skip)]
fn fallback_groups(entries: &[FallbackChainEntry]) -> Vec<String> {
    let mut groups = Vec::new();
    for entry in entries {
        if let FallbackChainEntry::Group(chain) = entry {
            groups.extend(chain.keys().cloned());
        }
    }
    groups
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn clients_config(config: &Config) -> ClientsConfig {
    let settings = &config.sections.deployment_clients;
    let clock: ClientClock = Arc::new(SystemTime::now);
    ClientsConfig {
        clients: Arc::new(CachedClients::new(
            Duration::from_secs(settings.client_ttl_seconds),
            clock,
        )),
        default_max_parallel_requests: settings.default_max_parallel_requests,
    }
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn deployments_config(wiring: &Wiring) -> DeploymentsConfig {
    let sections = &wiring.config.sections;
    let global = sections.routing_timeouts.global;
    let router = &sections.routing_timeouts.router;
    let configured = global.explicitly_set.then_some(global.seconds);
    DeploymentsConfig {
        default_litellm_params: wiring.settings.default_litellm_params.clone(),
        timeout: Some(router.timeout.unwrap_or(global.seconds)),
        request_timeout: router.timeout.and(configured),
        stream_timeout: router.stream_timeout,
        explicit_timeout: router.timeout,
        configured_request_timeout: configured,
        pass_through_timeout: Some(sections.passthrough_request_policies.request_timeout),
    }
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn messages_config(wiring: &Wiring) -> MessagesConfig {
    MessagesConfig {
        fallbacks: Arc::clone(&wiring.backing.fallbacks),
        plans: wiring.plans.clone(),
        weighted_failover: wiring.config.sections.weighted_failover,
    }
}
