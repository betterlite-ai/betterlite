use std::error::Error;
use std::mem;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_a2a::agent_card::ProtocolVersion;
use betterlite_a2a::completion_bridge::A2A_USER_API_KEY_HASH_PARAM;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::request_quota_view::{RequestQuotaViewExt as _, ServerOnlyFields};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::agents::json::AgentJson;
use betterlite_core::api::request_metadata_safety::identity::get_chain_id_from_headers;
use betterlite_core::api::responses_input_content::is_truthy;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_proxy::agent_endpoints::a2a_forwarding::backend_auth::{
    AgentParams, resolve_backend_auth,
};
use betterlite_proxy::agent_endpoints::a2a_forwarding::headers::{
    ForwardingInput, HeaderPairs, forwarding_headers,
};
use betterlite_proxy::agent_endpoints::a2a_forwarding::{enforce_inbound_trace_id, jsonrpc_error};
use betterlite_server_management::pre_call::route_type::RouteType;
use betterlite_server_management::pre_call::step_port::PreCallInput;
use indexmap::IndexMap;

use super::card::{CARD_FIELD, check_access, stored_field};
use super::error::{Halt, InvokeError};
use super::headers::{agent_headers, caller_identity, lowercase_headers};
use super::request::{RpcCall, json_label};
use super::served::served_version;
use super::{A2aRouteState, A2aServices, AuthFailure, Invocation};

const SERVER_ERROR: i64 = -32_000;
const PROVIDER_KEY: &str = "custom_llm_provider";
const GUARDRAILS_KEY: &str = "guardrails";

// The agent's side of the call once every check passed and the pre-call step ran
pub struct Prepared {
    pub agent_id: String,
    pub served: ProtocolVersion,
    pub agent_url: Option<String>,
    pub model: String,
    pub litellm_params: AgentParams,
    pub logging: LoggingState,
    pub forwarding: Option<HeaderPairs>,
}

#[must_use]
pub fn no_url(call: &Invocation) -> Response {
    let message = format!("Agent '{}' has no URL configured", call.agent_id);
    let body = Json(jsonrpc_error(&call.body_id, SERVER_ERROR, &message));
    (StatusCode::INTERNAL_SERVER_ERROR, body).into_response()
}

// The agent once it was found, allowed and its params read; the body fields and the pre-call step come after
struct Checked {
    agent: AgentResponse,
    served: ProtocolVersion,
    agent_url: Option<String>,
    model: String,
    litellm_params: AgentParams,
}

// the caller identity is read before the step, and the forwarded headers and guardrails come from the step's data
pub async fn prepare<P>(
    state: &A2aRouteState<P>,
    call: &mut Invocation,
    rpc: &RpcCall,
) -> Result<Prepared, Halt<AuthFailure<P>>>
where
    P: A2aServices,
{
    let checked = check_agent(state, call, rpc).await?;
    fill_body::<AuthFailure<P>>(&mut call.data, &checked.agent.agent_id, &checked.model)?;
    let caller = caller_identity(&call.key).map_err(InvokeError::<AuthFailure<P>>::Caller)?;
    let logging = pre_call(state, call).await?;
    let forwarding =
        forward_headers(state, call, &checked.agent, &checked.litellm_params, caller).await?;
    merge_guardrails(&mut call.data, &checked.litellm_params);
    Ok(Prepared {
        agent_id: checked.agent.agent_id,
        served: checked.served,
        agent_url: checked.agent_url,
        model: checked.model,
        litellm_params: checked.litellm_params,
        logging,
        forwarding,
    })
}

async fn check_agent<P>(
    state: &A2aRouteState<P>,
    call: &mut Invocation,
    rpc: &RpcCall,
) -> Result<Checked, Halt<AuthFailure<P>>>
where
    P: A2aServices,
{
    let Some(agent) = state.agents.agent(&call.agent_id).await else {
        let message = format!("Agent '{}' not found", call.agent_id);
        let body = Json(jsonrpc_error(&call.body_id, SERVER_ERROR, &message));
        return Err(Halt::Answer(Box::new(
            (StatusCode::NOT_FOUND, body).into_response(),
        )));
    };
    let card = stored_field::<AuthFailure<P>>(&agent.agent_card_params, CARD_FIELD)?;
    let headers = lowercase_headers(&call.parts.headers);
    let served = served_version(&card, rpc.original_method.as_deref(), &headers);
    check_access::<AuthFailure<P>>(state.access.as_ref(), &agent, &call.agent_id, &call.key)
        .await?;
    mark_invoked(&mut call.key, &agent.agent_id);
    let litellm_params = checked_params::<AuthFailure<P>>(&agent, &call.key, &headers)?;
    let agent_url = card
        .get("url")
        .and_then(AgentJson::as_str)
        .filter(|url| !url.is_empty())
        .map(str::to_owned);
    let agent_name = card.get("name").map(json_label);
    let model = format!(
        "a2a_agent/{}",
        agent_name.unwrap_or_else(|| call.agent_id.clone())
    );
    if agent_url.is_none() && !is_truthy(litellm_params.get(PROVIDER_KEY)) {
        return Err(Halt::Answer(Box::new(no_url(call))));
    }
    Ok(Checked {
        agent,
        served,
        agent_url,
        model,
        litellm_params,
    })
}

// agent.litellm_params or {}, after the trace id check, with the key hash the completion bridge reads
fn checked_params<Auth>(
    agent: &AgentResponse,
    key: &UserAPIKeyAuth,
    headers: &IndexMap<String, String>,
) -> Result<AgentParams, InvokeError<Auth>>
where
    Auth: Error + 'static,
{
    let stored = agent.litellm_params.as_ref();
    let parsed = stored.map(|params| stored_field::<Auth>(params, "litellm_params"));
    let params = parsed.transpose()?;
    let chain_id = get_chain_id_from_headers(headers);
    enforce_inbound_trace_id(&agent.agent_id, params.as_ref(), chain_id.as_deref())
        .map_err(InvokeError::<Auth>::Forwarding)?;
    keyed_params(params.unwrap_or_default(), key)
}

// user_api_key_dict.invoked_agent_id = agent.agent_id; the only writer also sets three fields, and they keep their values
fn mark_invoked(key: &mut UserAPIKeyAuth, agent_id: &str) {
    let view = key.request_quota_view();
    let fields = ServerOnlyFields {
        managed_agent_policy: view.managed_agent_policy.cloned(),
        invoked_agent_id: Some(agent_id.to_owned()),
        invoked_agent_policy: view.invoked_agent_policy.cloned(),
        source_team_rpm_limits: view.source_team_rpm_limits.cloned(),
    };
    key.attach_server_only_fields(fields);
}

// the completion bridge scopes provider-side session state by the caller's key hash, not the client's contextId
fn keyed_params<Auth>(
    mut params: AgentParams,
    key: &UserAPIKeyAuth,
) -> Result<AgentParams, InvokeError<Auth>>
where
    Auth: Error + 'static,
{
    if !is_truthy(params.get(PROVIDER_KEY)) {
        return Ok(params);
    }
    let encoded = serde_json::to_value(key).map_err(InvokeError::<Auth>::Data)?;
    if let Some(hash) = encoded.get("api_key").filter(|hash| is_truthy(Some(*hash))) {
        params.insert(A2A_USER_API_KEY_HASH_PARAM.to_owned(), hash.clone());
    }
    Ok(params)
}

fn fill_body<Auth>(data: &mut JsonMap, agent_id: &str, model: &str) -> Result<(), InvokeError<Auth>>
where
    Auth: Error + 'static,
{
    let metadata = data
        .entry("metadata")
        .or_insert_with(|| AgentJson::Object(JsonMap::new()));
    let AgentJson::Object(fields) = metadata else {
        return Err(InvokeError::Metadata);
    };
    let id = AgentJson::String(agent_id.to_owned());
    let mut model_info = JsonMap::new();
    model_info.insert("id".to_owned(), id.clone());
    fields.insert("agent_id".to_owned(), id.clone());
    fields.insert(
        "model_group".to_owned(),
        AgentJson::String(model.to_owned()),
    );
    fields.insert("model_info".to_owned(), AgentJson::Object(model_info));
    data.insert("agent_id".to_owned(), id);
    data.insert("model".to_owned(), AgentJson::String(model.to_owned()));
    data.insert(
        PROVIDER_KEY.to_owned(),
        AgentJson::String("a2a_agent".to_owned()),
    );
    Ok(())
}

// common_processing_pre_call_logic with route type asend_message; a failure reports the data as the step held it
async fn pre_call<P>(
    state: &A2aRouteState<P>,
    call: &mut Invocation,
) -> Result<LoggingState, Halt<AuthFailure<P>>>
where
    P: A2aServices,
{
    let input = PreCallInput {
        data: mem::take(&mut call.data),
        request: &call.parts,
        key: &call.key,
        route_type: RouteType::SendMessage,
        version: Some(state.version.as_str()),
        model: None,
        skip_guardrails: false,
    };
    match state.pre_call.pre_call(input).await {
        Ok(output) => {
            call.data = output.data;
            Ok(output.logging)
        }
        Err(error) => {
            call.data = error.data;
            Err(Halt::Failed(InvokeError::PreCall(error.failure)))
        }
    }
}

async fn forward_headers<P>(
    state: &A2aRouteState<P>,
    call: &Invocation,
    agent: &AgentResponse,
    litellm_params: &AgentParams,
    caller: HeaderPairs,
) -> Result<Option<HeaderPairs>, InvokeError<AuthFailure<P>>>
where
    P: A2aServices,
{
    let merged = agent_headers(agent, &lowercase_headers(&call.parts.headers));
    let provider = litellm_params.get(PROVIDER_KEY).and_then(AgentJson::as_str);
    let backend_auth =
        resolve_backend_auth(&state.app_auth, &state.hop_auth, litellm_params, provider)
            .await
            .map_err(InvokeError::BackendAuth)?;
    let trace_id = call
        .data
        .get("litellm_trace_id")
        .filter(|trace| is_truthy(Some(*trace)))
        .map(json_label);
    Ok(forwarding_headers(&ForwardingInput {
        caller_identity: caller,
        trace_id,
        agent_extra_headers: merged.map(|headers| headers.into_iter().collect()),
        backend_auth,
    }))
}

// a2a_agent/* has no router deployment, so the step merged no model guardrails; the agent's own join the request's
fn merge_guardrails(data: &mut JsonMap, litellm_params: &AgentParams) {
    let Some(agent_guardrails) = litellm_params
        .get(GUARDRAILS_KEY)
        .filter(|guardrails| is_truthy(Some(*guardrails)))
    else {
        return;
    };
    let mut merged = listed(
        data.get(GUARDRAILS_KEY)
            .filter(|guardrails| is_truthy(Some(*guardrails))),
    );
    let added: Vec<AgentJson> = listed(Some(agent_guardrails))
        .into_iter()
        .filter(|guardrail| !merged.contains(guardrail))
        .collect();
    merged.extend(added);
    data.insert(GUARDRAILS_KEY.to_owned(), AgentJson::Array(merged));
}

fn listed(value: Option<&AgentJson>) -> Vec<AgentJson> {
    match value {
        None => Vec::new(),
        Some(AgentJson::Array(items)) => items.clone(),
        Some(single) => vec![single.clone()],
    }
}
