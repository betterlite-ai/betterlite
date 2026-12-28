use betterlite_models::decisions::Json;

use crate::call_setup::RequestMap;
use crate::completion_request::call::{PreparedCall, PreparedCompletion};

pub mod convert;
pub mod error;
pub mod execution;
mod outcome;
pub mod responses_ports;
pub mod runner;
mod runner_support;
pub mod service;
mod service_ports;
mod transport;

mod tests;

// The keys the plan reads as its own fields; everything else travels as provider parameters.
const STRUCTURAL_KEYS: [&str; 7] = [
    "model",
    "messages",
    "stream",
    "tools",
    "mock_tool_calls",
    "_skip_mcp_handler",
    "_skip_responses_api_bridge",
];

pub(crate) fn enrich_prepared(
    prepared: PreparedCompletion,
    request: &RequestMap,
) -> PreparedCompletion {
    let PreparedCompletion::McpLoop(mut call) = prepared else {
        return prepared;
    };
    enrich_call(&mut call, request);
    PreparedCompletion::McpLoop(call)
}

// B5655 stops before the router steps, so the request's stream flag and provider options arrive here.
fn enrich_call(call: &mut PreparedCall, request: &RequestMap) {
    call.stream = matches!(request.get("stream"), Some(Json::Bool(true)));
    for (name, value) in request {
        if !STRUCTURAL_KEYS.contains(&name.as_str()) && !call.kwargs.contains_key(name) {
            call.kwargs.insert(name.clone(), value.clone());
        }
    }
}

use self::runner::ChatMcpRunner;
use crate::completion_call::error::CompletionCallError;
use betterlite_config::sections::responses_mcp_execute::Settings;
use betterlite_core::api::{
    api_boundaries::ApiLimits,
    chat_mcp_plans::ChatMcpPlanError,
    responses_mcp_discovery::{McpToolListing, records::DiscoverySettings},
};
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use std::time::Duration;

// A gateway already owns the transport, cancellation and session cleanup.
pub struct PortRunner<P: McpToolListing> {
    service: P,
    discovery: DiscoverySettings,
    settings: Settings,
    prefixes: PrefixPolicy,
    counter: Option<CollectedCounter>,
    limits: ApiLimits,
    clock: fn() -> i64,
    plan_timeout: Duration,
    loop_timeout: Duration,
    error: fn(ChatMcpPlanError<P::Error>) -> CompletionCallError,
}
impl ChatMcpRunner {
    #[must_use]
    pub fn with_ports<P: McpToolListing>(
        service: P,
        discovery: DiscoverySettings,
        settings: Settings,
        timeout: Duration,
    ) -> PortRunner<P> {
        let prefixes = PrefixPolicy {
            separator: discovery.tags.separator.clone(),
            short_prefix_enabled: discovery.tags.short_prefix_enabled,
        };
        PortRunner {
            service,
            discovery,
            settings,
            prefixes,
            counter: CollectedCounter::bundled(),
            limits: ApiLimits::default(),
            clock: || chrono::Utc::now().timestamp(),
            plan_timeout: timeout,
            loop_timeout: timeout,
            error: |failure| CompletionCallError::Conversion {
                message: failure.to_string(),
            },
        }
    }
}
use betterlite_core::api::{
    chat_mcp_plans::records::{ChatMcpPlansResult, InitialCall},
    responses_mcp_discovery::records::ResponsesMcpDiscoveryResult,
};
fn plan_calls(
    plan: &ChatMcpPlansResult<Json>,
) -> Result<(&InitialCall, &ResponsesMcpDiscoveryResult<Json>), CompletionCallError> {
    let Some(follow_up) = plan.follow_up.as_ref() else {
        return Err(CompletionCallError::Conversion {
            message: "the MCP plan carries no follow-up call".to_owned(),
        });
    };
    let Some(discovery) = plan.discovery.as_ref() else {
        return Err(CompletionCallError::Conversion {
            message: "the MCP plan discovered no servers".to_owned(),
        });
    };
    Ok((follow_up, discovery))
}
