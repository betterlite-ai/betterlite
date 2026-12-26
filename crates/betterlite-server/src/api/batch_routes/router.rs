use crate::app::inference::router_calls::error::{MessagesSetup, RouterCallsError};
use crate::app::inference::router_completion::{RouterPortError, router_completion};
use crate::routes::anthropic_messages::gateway::GatewayRouterMessages;
use crate::routing::fallback_attempts::{FallbackAccess, FallbackBudget};
use crate::routing::router_core::startup::startup_services;
use crate::routing::{retry_policy, routing_timeouts};
use crate::state::ServerState;
use crate::state::request_setup::snapshot;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_records::BatchRecords;
use betterlite_router_ports::call_ports::batch_calls::{
    BatchCredentialsAdapter, LlmProviderAdapter,
};
use betterlite_router_ports::call_ports::batch_retrieve::{HealthyListAdapter, ModelListAdapter};
use betterlite_router_ports::call_ports::controls::FallbackControlsAdapter;
use betterlite_router_ports::call_ports::deployments::{
    DeploymentsConfig, GenericDeploymentsAdapter,
};
use betterlite_router_ports::call_ports::endpoints::EndpointModelsAdapter;
use betterlite_router_ports::call_ports::fallbacks::GenericFallbacksAdapter;
use betterlite_router_ports::call_ports::messages_attempt::MessagesConfig;
use betterlite_router_ports::call_ports::messages_call::MessagesCallAdapter;
use betterlite_router_ports::call_ports::messages_entry::MessagesEntryAdapter;
use betterlite_router_ports::call_ports::providers::GenericProvidersAdapter;
use betterlite_router_ports::call_ports::refusal::{RefusalChecksAdapter, RefusalConfig};
use betterlite_router_ports::completion_ports::fallbacks::FallbacksConfig;
use betterlite_router_ports::router_source::RouterSource;
use betterlite_sdk::router_batch_calls::{BatchCallPorts, RouterBatchCalls};
use betterlite_sdk::router_call_contract::GenericCallExecutor;
use betterlite_sdk::router_generic::RouterGenericParts;
use std::sync::{Arc, Weak};

// The global executor list is closed at startup. Bind only the cancel executor to the shared selection and credential services.
pub(super) fn build(
    server: &Arc<ServerState>,
    executor: Arc<dyn GenericCallExecutor>,
) -> Result<RouterBatchCalls, RouterCallsError> {
    let config = &server.config.sections;
    let retries = retry_policy::resolve(&config.retry_policy);
    let deadlines = routing_timeouts::resolve(&config.routing_timeouts)
        .map_err(|error| RouterPortError::Timeouts(Box::new(error)))?;
    let services =
        startup_services(server).map_err(|error| RouterPortError::Services(Box::new(error)))?;
    let state = Arc::downgrade(server);
    let policy = Arc::new(FallbacksConfig {
        services: Arc::new(services),
        access: Some(Arc::new(FallbackAccess {
            state: Weak::clone(&state),
        })),
        budget: Some(Arc::new(FallbackBudget { state })),
        max_fallbacks: config.fallback_plans.max_fallbacks,
        timeouts: deadlines.router,
        num_retries: retries.num_retries,
        policies: retries.policies,
        backoff: retries.backoff,
    });
    let handle = Arc::clone(&server.shared.router);
    let source: Arc<dyn RouterSource> = handle;
    let ports = batch_ports(server, Arc::clone(&source), &policy);
    let parts = parts(server, source, policy)?;
    let executors = vec![(String::from("acancel_batch"), executor)];
    RouterBatchCalls::new(parts, ports, executors).map_err(RouterCallsError::Executors)
}

fn batch_ports(
    server: &ServerState,
    source: Arc<dyn RouterSource>,
    policy: &FallbacksConfig,
) -> BatchCallPorts {
    let registry = Arc::clone(&server.shared.credentials);
    BatchCallPorts {
        credentials: Arc::new(BatchCredentialsAdapter {
            credentials: Arc::new(move || snapshot(&registry.credential_list())),
            source: Arc::clone(&source),
        }),
        healthy: Arc::new(HealthyListAdapter {
            source: Arc::clone(&source),
            services: Arc::clone(&policy.services),
        }),
        models: Arc::new(ModelListAdapter {
            source: Arc::clone(&source),
        }),
        records: BatchRecords {
            limits: ApiLimits::default(),
        },
        llm_providers: Arc::new(LlmProviderAdapter { source }),
    }
}

fn deployments(server: &ServerState, source: Arc<dyn RouterSource>) -> GenericDeploymentsAdapter {
    let config = &server.config.sections;
    let settings = &config.routing_timeouts;
    let timeout = settings.router.timeout;
    let default = settings.global;
    let configured = default.explicitly_set.then_some(default.seconds);
    GenericDeploymentsAdapter {
        source,
        config: Arc::new(DeploymentsConfig {
            explicit_timeout: timeout,
            configured_request_timeout: configured,
            timeout: timeout.or(Some(default.seconds)),
            request_timeout: timeout.and(configured),
            stream_timeout: settings.router.stream_timeout,
            pass_through_timeout: Some(config.passthrough_request_policies.request_timeout),
            default_litellm_params: settings.default_litellm_params.clone(),
        }),
    }
}

fn parts(
    server: &Arc<ServerState>,
    source: Arc<dyn RouterSource>,
    policy: Arc<FallbacksConfig>,
) -> Result<RouterGenericParts, RouterCallsError> {
    let sections = &server.config.sections;
    let dispatcher = GatewayRouterMessages::new(server)
        .map_err(|error| RouterCallsError::Messages(MessagesSetup(error)))?;
    let config = MessagesConfig {
        fallbacks: Arc::clone(&policy),
        plans: sections.fallback_plans.clone(),
        weighted_failover: sections.weighted_failover,
    };
    let refusal = RefusalConfig {
        settings: sections.fallback_plans.clone(),
    };
    Ok(RouterGenericParts {
        completion: router_completion(server)?.completion,
        deployments: Arc::new(deployments(server, Arc::clone(&source))),
        fallbacks: Arc::new(GenericFallbacksAdapter {
            source: Arc::clone(&source),
            config: policy,
        }),
        messages: Arc::new(MessagesCallAdapter {
            source: Arc::clone(&source),
            dispatcher: Arc::new(dispatcher),
        }),
        entry: Arc::new(MessagesEntryAdapter {
            source: Arc::clone(&source),
            config: Arc::new(config),
        }),
        refusal: Arc::new(RefusalChecksAdapter {
            source: Arc::clone(&source),
            config: Arc::new(refusal),
        }),
        controls: Arc::new(FallbackControlsAdapter {
            source: Arc::clone(&source),
        }),
        endpoints: Arc::new(EndpointModelsAdapter {
            source: Arc::clone(&source),
        }),
        providers: Arc::new(GenericProvidersAdapter { source }),
    })
}
