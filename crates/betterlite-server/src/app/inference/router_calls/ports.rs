use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_router::fallback_attempts::hops::{FallbackAccessCheck, FallbackBudgetCheck};
use betterlite_router::router_core::services::RouteServices;
use betterlite_router_ports::call_ports::controls::FallbackControlsAdapter;
use betterlite_router_ports::call_ports::deployments::{
    DeploymentsConfig, GenericDeploymentsAdapter,
};
use betterlite_router_ports::call_ports::endpoints::EndpointModelsAdapter;
use betterlite_router_ports::call_ports::fallbacks::{
    BlockingFallbacksAdapter, GenericFallbacksAdapter,
};
use betterlite_router_ports::call_ports::messages_attempt::MessagesConfig;
use betterlite_router_ports::call_ports::messages_call::MessagesCallAdapter;
use betterlite_router_ports::call_ports::messages_entry::MessagesEntryAdapter;
use betterlite_router_ports::call_ports::pre_call::{PreCallChecksAdapter, PreCallConfig};
use betterlite_router_ports::call_ports::providers::GenericProvidersAdapter;
use betterlite_router_ports::call_ports::refusal::{RefusalChecksAdapter, RefusalConfig};
use betterlite_router_ports::completion_ports::fallbacks::FallbacksConfig;
use betterlite_router_ports::router_source::RouterSource;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_generic::RouterGenericParts;
use betterlite_sdk::router_generic::ports::{MessagesCall, MessagesEntry, RefusalChecks};
use betterlite_sdk::router_single_calls::ports::{BlockingFallbacks, PreCallChecks};

use super::error::{MessagesSetup, RouterCallsError};
use crate::app::inference::router_completion::{RouterPortError, RouterSeam};
use crate::messages_call::cached::routed::CachedMessagesEntry;
use crate::routes::anthropic_messages::gateway::GatewayRouterMessages;
use crate::routing::fallback_attempts::{FallbackAccess, FallbackBudget};
use crate::routing::retry_policy;
use crate::routing::router_core::startup::startup_services;
use crate::routing::routing_timeouts as timeouts;
use crate::state::ServerState;

// B10552's adapters over the startup router: the generic call's parts and the single calls' blocking walk.
pub(super) struct CallPorts {
    pub(super) source: Arc<dyn RouterSource>,
    pub(super) fallbacks: Arc<FallbacksConfig>,
    pub(super) generic: RouterGenericParts,
    pub(super) blocking: Arc<dyn BlockingFallbacks>,
    pub(super) checks: Arc<dyn PreCallChecks>,
}

// The messages ports share one dispatcher and one fallback walk.
struct MessagesPorts {
    messages: Arc<dyn MessagesCall>,
    entry: Arc<dyn MessagesEntry>,
    refusal: Arc<dyn RefusalChecks>,
}

pub(super) fn call_ports(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
    completion: &RouterCompletion,
) -> Result<CallPorts, RouterCallsError> {
    let router_handle = Arc::clone(&seam.router);
    let source: Arc<dyn RouterSource> = router_handle;
    let fallbacks = Arc::new(fallbacks_config(state, seam)?);
    let generic = generic_ports(state, seam, completion, &source, &fallbacks)?;
    let checks = Arc::new(PreCallChecksAdapter {
        source: Arc::clone(&source),
        config: Arc::new(PreCallConfig { checks: Vec::new() }),
    });
    let blocking = Arc::new(BlockingFallbacksAdapter {
        source: Arc::clone(&source),
        config: Arc::clone(&fallbacks),
    });
    Ok(CallPorts {
        source,
        fallbacks,
        generic,
        blocking,
        checks,
    })
}

fn generic_ports(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
    completion: &RouterCompletion,
    source: &Arc<dyn RouterSource>,
    fallbacks: &Arc<FallbacksConfig>,
) -> Result<RouterGenericParts, RouterCallsError> {
    let messages = messages_ports(state, seam, source, Arc::clone(fallbacks))?;
    Ok(RouterGenericParts {
        completion: completion.clone(),
        fallbacks: Arc::new(GenericFallbacksAdapter {
            source: Arc::clone(source),
            config: Arc::clone(fallbacks),
        }),
        deployments: Arc::new(GenericDeploymentsAdapter {
            source: Arc::clone(source),
            config: Arc::new(deployments_config(seam.config)),
        }),
        providers: Arc::new(GenericProvidersAdapter {
            source: Arc::clone(source),
        }),
        endpoints: Arc::new(EndpointModelsAdapter {
            source: Arc::clone(source),
        }),
        controls: Arc::new(FallbackControlsAdapter {
            source: Arc::clone(source),
        }),
        refusal: messages.refusal,
        messages: messages.messages,
        entry: messages.entry,
    })
}

fn messages_ports(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
    source: &Arc<dyn RouterSource>,
    fallbacks: Arc<FallbacksConfig>,
) -> Result<MessagesPorts, RouterCallsError> {
    let sections = &seam.config.sections;
    let dispatcher = GatewayRouterMessages::new(state, seam)
        .map_err(|error| RouterCallsError::Messages(MessagesSetup(error)))?;
    let config = MessagesConfig {
        fallbacks,
        plans: sections.fallback_plans.clone(),
        weighted_failover: sections.weighted_failover,
    };
    Ok(MessagesPorts {
        messages: Arc::new(MessagesCallAdapter {
            source: Arc::clone(source),
            dispatcher: Arc::new(dispatcher),
        }),
        entry: CachedMessagesEntry::new(
            state,
            MessagesEntryAdapter {
                source: Arc::clone(source),
                config: Arc::new(config),
            },
        ),
        refusal: Arc::new(RefusalChecksAdapter {
            source: Arc::clone(source),
            config: Arc::new(RefusalConfig {
                settings: sections.fallback_plans.clone(),
            }),
        }),
    })
}

// The generic walk reads the same retry, timeout, access and budget settings as the chat walk.
fn fallbacks_config(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
) -> Result<FallbacksConfig, RouterCallsError> {
    let sections = &seam.config.sections;
    let services = startup_services(state, seam.config, seam.runtime, &seam.cache)
        .map_err(|source| RouterPortError::Services(Box::new(source)))?;
    let route_services: Arc<dyn RouteServices> = Arc::new(services);
    let router_timeouts = timeouts::resolve(&sections.routing_timeouts)
        .map_err(|source| RouterPortError::Timeouts(Box::new(source)))?
        .router;
    let access: Arc<dyn FallbackAccessCheck> = Arc::new(FallbackAccess {
        state: Arc::downgrade(state),
    });
    let budget: Arc<dyn FallbackBudgetCheck> = Arc::new(FallbackBudget {
        state: Arc::downgrade(state),
    });
    let retries = retry_policy::resolve(&sections.retry_policy);
    Ok(FallbacksConfig {
        policies: retries.policies,
        num_retries: retries.num_retries,
        backoff: retries.backoff,
        timeouts: router_timeouts,
        max_fallbacks: sections.fallback_plans.max_fallbacks,
        access: Some(access),
        budget: Some(budget),
        services: route_services,
    })
}

// Router.__init__ keeps timeout and stream_timeout as given; get_configured_request_timeout answers litellm.request_timeout only when a config or REQUEST_TIMEOUT value set it.
pub(super) fn deployments_config(config: &Config) -> DeploymentsConfig {
    let sections = &config.sections;
    let global = sections.routing_timeouts.global;
    let router = &sections.routing_timeouts.router;
    let configured = global.explicitly_set.then_some(global.seconds);
    DeploymentsConfig {
        default_litellm_params: sections.routing_timeouts.default_litellm_params.clone(),
        timeout: Some(router.timeout.unwrap_or(global.seconds)),
        request_timeout: router.timeout.and(configured),
        stream_timeout: router.stream_timeout,
        explicit_timeout: router.timeout,
        configured_request_timeout: configured,
        pass_through_timeout: Some(sections.passthrough_request_policies.request_timeout),
    }
}
