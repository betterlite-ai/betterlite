use std::collections::BTreeMap;
use std::future::ready;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_mcp::auth::object_permission_hydration::record::McpAuth;
use betterlite_mcp::client::tools::result::ToolCallResult;
use betterlite_mcp::request_headers::client_headers::oauth2_headers;
use betterlite_mcp::rest_access::allowed::{AccessContexts, AllowedForCall};
// ast-grep-ignore: no-long-names - the shared allowed-server entry point from B4727
use betterlite_mcp::rest_access::allowed::resolve_allowed_servers_with_ip_filter;
use betterlite_mcp::rest_access::error::RestAccessError;
use betterlite_mcp::rest_access::user_tokens::{UserTokenReads, user_oauth_extra_headers};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::result_conversion::complete_call_tool_result;
use betterlite_mcp::wire_compat::tool_outcome::{ToolOutcome, WireCompat};
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::{DateTime, FixedOffset, Utc};
use futures_util::FutureExt as _;
use secrecy::{ExposeSecret as _, SecretString};

use crate::api::mcp_rest_tools::facts::RequestFacts;
use crate::api::mcp_rest_tools::reply::ToolListReply;
use crate::mcp::hook_payloads::ToolArguments;
use crate::mcp::ops_execution::types::RequestData;
use crate::mcp::upstream_auth::Headers as UpstreamHeaders;
use crate::pre_call::step_port::PreCallOutput;

use super::ToolCallState;
use super::failure::ToolCallFailure;
use super::fields;
use super::flow::{CallBody, PreCallOptions, run_pre_call};
use super::logging::{finish_call, logged};
use super::ports::{CallLog, ExecuteToolCall, ToolCallDeps, ToolCallLogs, ToolCallPorts};
use super::stamp::stamp_mcp_tool_metadata;

// Everything the execute phase reads after the pre-call, its stamp and the key's allowed servers
struct Prepared<'call> {
    started: DateTime<FixedOffset>,
    tool_name: &'call str,
    arguments: ToolArguments,
    data: JsonMap,
    request_data: RequestData,
    log: Box<dyn CallLog>,
    allowed: AllowedForCall,
    oauth: Option<UpstreamHeaders>,
}

pub(super) async fn call_direct<P, L>(
    state: &ToolCallState<P, L>,
    auth: &UserAPIKeyAuth,
    facts: &RequestFacts,
    call: CallBody<'_>,
    server_id: &str,
) -> Result<ToolListReply, ToolCallFailure>
where
    P: ToolCallDeps,
    L: ToolCallLogs,
{
    let prepared = prepare(state, auth, facts, call, server_id).await?;
    let (executed, tool_started) = execute(state.ports.as_ref(), auth, facts, &prepared).await?;
    let result = match executed {
        ToolCallResult::Complete(result) => result,
        ToolCallResult::InputRequired(result) => {
            complete_call_tool_result(ToolOutcome::InputRequired(result), WireCompat::Legacy)
        }
    };
    finish_call(
        prepared.log.as_ref(),
        result,
        tool_started,
        auth,
        &prepared.request_data,
    )
    .await
}

async fn prepare<'call, P, L>(
    state: &ToolCallState<P, L>,
    auth: &UserAPIKeyAuth,
    facts: &RequestFacts,
    call: CallBody<'call>,
    server_id: &str,
) -> Result<Prepared<'call>, ToolCallFailure>
where
    P: ToolCallDeps,
    L: ToolCallLogs,
{
    let started = Utc::now().fixed_offset();
    let mut body = call.body;
    let model = JsonValue::String(format!("MCP: {}", call.tool_name));
    body.insert("model".to_owned(), model);
    fields::merge_model_group(&mut body, call.tool_name)?;
    let options = PreCallOptions(true, started);
    let output = run_pre_call(state, auth, call.parts, body, options).await?;
    let PreCallOutput { mut data, logging } = output;
    fields::insert_auth_headers(&mut data, &facts.mcp);
    let request_data = serde_json::from_value(JsonValue::Object(data.clone()))?;
    let log = state.logs.call_log(logging, &request_data);
    stamp_mcp_tool_metadata(&state.registry, log.as_ref(), server_id, call.tool_name).await;
    let access = resolve_access(state, auth, server_id, facts.client_ip.as_deref()).await;
    let failed = access.map_err(ToolCallFailure::from_access);
    let allowed = logged(log.as_ref(), failed, started, Some(auth), &request_data).await?;
    let oauth = resolve_oauth_headers(state.ports.as_ref(), auth, facts, &allowed).await;
    Ok(Prepared {
        started,
        tool_name: call.tool_name,
        arguments: call.arguments,
        data,
        request_data,
        log,
        allowed,
        oauth,
    })
}

// The helper owns the resolution and its refusals; these ready ports replay the lookups read before the guard
struct ResolvedPorts(Vec<UserAPIKeyAuth>, Vec<String>);

impl AccessContexts for ResolvedPorts {
    fn contexts(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<UserAPIKeyAuth>, RestAccessError>> + Send {
        ready(Ok(self.0.clone()))
    }

    fn allowed_servers(
        &self,
        _context: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<String>, RestAccessError>> + Send {
        ready(Ok(self.1.clone()))
    }
}

async fn resolve_access<P, L>(
    state: &ToolCallState<P, L>,
    auth: &UserAPIKeyAuth,
    server_id: &str,
    client_ip: Option<&str>,
) -> Result<AllowedForCall, RestAccessError>
where
    P: AccessContexts,
    L: ToolCallLogs,
{
    let contexts = state.ports.contexts(auth).await?;
    let mut allowed = Vec::new();
    for context in &contexts {
        allowed.extend(state.ports.allowed_servers(context).await?);
    }
    let replay = ResolvedPorts(contexts, allowed);
    let registry = state.registry.read().await;
    // ast-grep-ignore: no-long-names - B4727's shared entry point, polled once because its only awaits are the ready ports above
    resolve_allowed_servers_with_ip_filter(&registry, &replay, auth, server_id, client_ip)
        .now_or_never()
        .unwrap_or_else(|| Err(RestAccessError::Port("the resolution suspended".to_owned())))
}

// LiteLLM prefers the per-user OAuth token for the resolved server and falls back to the caller's own header
async fn resolve_oauth_headers<P>(
    ports: &P,
    auth: &UserAPIKeyAuth,
    facts: &RequestFacts,
    allowed: &AllowedForCall,
) -> Option<UpstreamHeaders>
where
    P: UserTokenReads,
{
    let target = allowed
        .servers
        .iter()
        .find(|server| server.fields.server_id == allowed.canonical_server_id);
    let server = target?;
    // LiteLLM reads user_id off the auth object; an unreadable record is the same as no user id
    let user_id = McpAuth::from_auth(auth)
        .ok()
        .and_then(|record| record.user_id);
    let user_oauth = user_oauth_extra_headers(ports, server, user_id.as_deref(), None).await;
    let headers: Option<UpstreamHeaders> = user_oauth.map(|headers| {
        headers
            .into_iter()
            .map(|(name, value)| (name, SecretString::from(value)))
            .collect()
    });
    headers.or_else(|| caller_oauth(facts, server))
}

fn caller_oauth(
    facts: &RequestFacts,
    server: &MCPServer,
) -> Option<BTreeMap<String, SecretString>> {
    let forwards = matches!(
        server.fields.auth_type,
        Some(MCPAuth::TruePassthrough | MCPAuth::OauthDelegate)
    );
    forwards.then(|| oauth2_headers(&facts.raw))
}

async fn execute<P>(
    ports: &P,
    auth: &UserAPIKeyAuth,
    facts: &RequestFacts,
    prepared: &Prepared<'_>,
) -> Result<(ToolCallResult, DateTime<FixedOffset>), ToolCallFailure>
where
    P: ToolCallPorts,
{
    let raw_headers: Vec<(String, SecretString)> = facts
        .mcp
        .raw_headers
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let guardrail_context = ports.resolve_guardrail_context(&prepared.data);
    let tool_started = Utc::now().fixed_offset();
    let call = ExecuteToolCall {
        log: prepared.log.logging(),
        root: facts.root.as_deref(),
        name: prepared.tool_name,
        arguments: &prepared.arguments,
        allowed_servers: &prepared.allowed.servers,
        requested_server_id: &prepared.allowed.canonical_server_id,
        auth: Some(auth),
        // LiteLLM reads the header back from the data dict, which an empty header never enters
        mcp_auth_header: facts
            .mcp
            .mcp_auth_header
            .as_ref()
            .filter(|header| !header.expose_secret().is_empty()),
        server_auth_headers: &facts.mcp.server_auth_headers,
        oauth2_headers: prepared.oauth.as_ref(),
        raw_headers: &raw_headers,
        client_ip: facts.client_ip.as_deref(),
        guardrail_context: &guardrail_context,
        request_data: &prepared.request_data,
        start_time: tool_started,
    };
    let executed = logged(
        prepared.log.as_ref(),
        ports.execute_mcp_tool(call).await,
        prepared.started,
        Some(auth),
        &prepared.request_data,
    )
    .await?;
    Ok((executed, tool_started))
}
