use self::outcome::execute_context;
use crate::completion_call::error::CompletionCallError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::responses_mcp_execute::Settings;
use betterlite_core::api::{
    api_boundaries::ApiLimits,
    chat_mcp_plans::{
        ChatMcpPlanError,
        records::{ChatMcpPlansInput, ChatMcpPlansResult},
    },
    responses_mcp_discovery::{
        McpToolListing as Listing, error::ResponsesMcpDiscoveryError as DiscoveryError,
        records::DiscoverySettings,
    },
    responses_mcp_execute::{
        McpToolExecution as Execute, logging::ExecutionLog as Log, records::CallContext,
    },
    responses_mcp_selection::ports::{
        McpServerRegistry as Registry, ToolsetCatalog as Catalog, ToolsetPermissionSource as Grants,
    },
};
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_models::decisions::Json;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use std::time::Duration;
use uuid::Uuid;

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

#[derive(Clone)]
pub struct GatewayRuntime {
    pub counter: CollectedCounter,
    pub clock: fn() -> i64,
    pub id: fn() -> Uuid,
}

#[derive(Clone)]
pub struct GatewayCaller {
    pub key: Option<UserAPIKeyAuth>,
    pub key_header: Option<String>,
    pub credentials: Vec<String>,
}

// A gateway already owns the transport, cancellation and session cleanup.
#[derive(Clone)]
pub struct PortRunner<P: Listing> {
    service: P,
    discovery: DiscoverySettings,
    settings: Settings,
    prefixes: PrefixPolicy,
    counter: CollectedCounter,
    id: fn() -> Uuid,
    limits: ApiLimits,
    clock: fn() -> i64,
    plan_timeout: Duration,
    loop_timeout: Duration,
    error: fn(ChatMcpPlanError<P::Error>) -> CompletionCallError,
}
impl GatewayRuntime {
    #[must_use]
    pub fn with_ports<P>(
        &self,
        service: P,
        discovery: DiscoverySettings,
        settings: Settings,
        timeout: Duration,
    ) -> PortRunner<P>
    where
        P: Listing,
        CompletionCallError: From<P::Error>,
    {
        let prefixes = PrefixPolicy {
            separator: discovery.tags.separator.clone(),
            short_prefix_enabled: discovery.tags.short_prefix_enabled,
        };
        PortRunner {
            service,
            discovery,
            settings,
            prefixes,
            counter: self.counter.clone(),
            id: self.id,
            limits: ApiLimits::default(),
            clock: self.clock,
            plan_timeout: timeout,
            loop_timeout: timeout,
            error: |failure| match failure {
                ChatMcpPlanError::Discovery(
                    DiscoveryError::Listing(source) | DiscoveryError::AllowedServers(source),
                ) => CompletionCallError::from(source),
                other => CompletionCallError::Conversion {
                    message: other.to_string(),
                },
            },
        }
    }
}

fn input_for(
    call: &PreparedCall,
    caller: Option<&GatewayCaller>,
) -> Result<ChatMcpPlansInput<Json>, CompletionCallError> {
    let mut input = convert::plan_input(call)?;
    if let Some(gateway) = caller {
        input.request.user_api_key_auth = gateway
            .key
            .as_ref()
            .map(|_| Json::Object(RequestMap::new()));
    }
    Ok(input)
}

pub fn gateway_context(
    plan: &ChatMcpPlansResult<Json>,
    caller: GatewayCaller,
) -> Result<CallContext, serde_json::Error> {
    let mut context = execute_context(plan);
    context.call_id = plan
        .discovery
        .as_ref()
        .and_then(|found| found.context.litellm_call_id.clone());
    context.proxy_logging = true;
    context.key_header_name = caller.key_header;
    context.upstream_header_names = caller.credentials;
    if let Some(discovery) = &plan.discovery {
        context.guardrail_context =
            serde_json::from_value(serde_json::to_value(&discovery.context.guardrail_context)?)?;
    }
    if let Some(key) = caller.key {
        context.principal = serde_json::from_value(serde_json::to_value(&key)?)?;
        context.auth = Some(key);
    }
    Ok(context)
}
