use self::{outcome::execute_context, service::McpServiceError::Denied};
use crate::completion_call::error::CompletionCallError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::responses_mcp_execute::Settings;
use betterlite_core::api::{
    api_boundaries::ApiLimits,
    chat_mcp_plans::{ChatMcpPlanError, records::ChatMcpPlansResult},
    request_principal_metadata::PrincipalFacts,
    responses_create::error::{ListingFailure, RoundError},
    responses_mcp_discovery::{
        McpToolListing as Listing, error::ResponsesMcpDiscoveryError as DiscoveryError,
        records::DiscoverySettings,
    },
    responses_mcp_dispatch::{
        adapter::FollowUpError, gateway_ports::GatewayPortError as Port,
        interception::DispatchPolicy,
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

use self::responses_ports::{ResponsesMcpPorts, ResponsesPortsError as PortError};
impl<C> DispatchPolicy<C, Port<C>> for ResponsesMcpPorts
where
    RoundError: From<C>,
{
    const CREATE: fn(C) -> RoundError = RoundError::from;
    const FOLLOW: fn(Port<C>) -> RoundError = |error| match error {
        Port::Create(source) => RoundError::from(source),
        Port::Rewrite(source) => RoundError::Request(FollowUpError::Rewrite(source)),
        Port::UnexpectedAnswer => RoundError::Request(FollowUpError::UnexpectedAnswer),
    };
    fn listing(error: PortError) -> ListingFailure {
        match error {
            PortError::Service(Denied(names)) => ListingFailure::SessionDenied(names),
            PortError::Auth(source) => ListingFailure::Json(source),
        }
    }
}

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
        PortRunner {
            service,
            prefixes: PrefixPolicy {
                separator: discovery.tags.separator.clone(),
                short_prefix_enabled: discovery.tags.short_prefix_enabled,
            },
            discovery,
            settings,
            counter: self.counter.clone(),
            id: self.id,
            limits: ApiLimits::default(),
            clock: self.clock,
            plan_timeout: timeout,
            loop_timeout: timeout,
            error: |failure| {
                let sdk_error = match failure {
                    ChatMcpPlanError::Discovery(
                        DiscoveryError::Listing(source) | DiscoveryError::AllowedServers(source),
                    ) => return CompletionCallError::from(source),
                    ChatMcpPlanError::Discovery(DiscoveryError::Preparation(source)) => {
                        ChatMcpPlanError::Discovery(DiscoveryError::Preparation(source))
                    }
                    ChatMcpPlanError::Limit(limit) => ChatMcpPlanError::Limit(limit),
                    ChatMcpPlanError::Expired(expired) => ChatMcpPlanError::Expired(expired),
                    ChatMcpPlanError::Timeout { source } => ChatMcpPlanError::Timeout { source },
                };
                CompletionCallError::McpPlan(Box::new(sdk_error))
            },
        }
    }
}

pub fn gateway_context(
    plan: &ChatMcpPlansResult<Json>,
    caller: GatewayCaller,
) -> Result<CallContext, serde_json::Error> {
    let mut context = execute_context(plan);
    context.proxy_logging = true;
    context.call_id = None;
    context.key_header_name = caller.key_header;
    context.upstream_header_names = caller.credentials;
    if let Some(source) = plan.discovery.as_ref().map(|discovery| &discovery.context) {
        context.call_id.clone_from(&source.litellm_call_id);
        context.guardrail_context =
            serde_json::from_value(serde_json::to_value(&source.guardrail_context)?)?;
    }
    if let Some(mut key) = caller.key {
        context.principal = gateway_principal(&mut key)?;
        context.auth = Some(key);
    }
    Ok(context)
}

// These admission stamps are omitted from serialized keys. Only project the managed fields that logging reads.
pub fn gateway_principal(key: &mut UserAPIKeyAuth) -> Result<PrincipalFacts, serde_json::Error> {
    use betterlite_auth::{
        agent_policy::{ManagedAgentContext, ManagedAgentMode},
        auth_key_validation::request_identity::request_identity,
        model_grant_intersection::stamp::matched_model_access_groups,
        request_quota_view::RequestQuotaViewExt as _,
        source_auth::managed_context,
    };
    let mut facts: PrincipalFacts = serde_json::from_value(serde_json::to_value(&*key)?)?;
    facts.managed_agent_context = managed_context(key).map(|view| ManagedAgentContext {
        agent_id: facts.agent_id.clone().unwrap_or_default(),
        mode: if view.autonomous {
            ManagedAgentMode::Autonomous
        } else {
            ManagedAgentMode::Delegated
        },
        user_id: view.user_id.map(str::to_owned),
        binding_revision: None,
        subject_oid: None,
    });
    facts.invoked_agent_id = key.request_quota_view().invoked_agent_id.map(str::to_owned);
    facts.matched_model_access_groups = matched_model_access_groups(key).to_vec();
    facts.budget_reservation =
        serde_json::from_value(serde_json::to_value(request_identity(key).reservation)?)?;
    Ok(facts)
}
