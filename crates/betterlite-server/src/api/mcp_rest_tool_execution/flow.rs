use crate::guardrails::pre_call_hook::EvaluationSink;
use crate::mcp::tool_precheck::records::{RequestLogger, record_guardrail_evals};
use crate::pre_call_step::step::HookLog;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_mcp::rest_access::acting::resolve_acting_auth;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::{DateTime, FixedOffset};
use http::request::Parts;
use opentelemetry::{Context, context::FutureExt as _};
use std::sync::{Arc, Mutex, PoisonError};

use crate::api::mcp_rest_tools::error::ToolListError;
use crate::api::mcp_rest_tools::facts::RequestFacts;
use crate::api::mcp_rest_tools::flow::ToolListRequest;
use crate::api::mcp_rest_tools::reply::ToolListReply;
use crate::mcp::hook_payloads::ToolArguments;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCallInput, PreCallOutput};

use super::ToolCallState;
use super::direct;
use super::failure::ToolCallFailure;
use super::fields;
use super::logging::logged;
use super::ports::{ToolCallDeps, ToolCallLogs};
use super::virtual_tool;

pub struct CallToolRequest<'request> {
    pub body: &'request [u8],
    pub header_pairs: &'request [(&'request [u8], &'request [u8])],
    pub parts: &'request Parts,
    pub peer: Option<&'request str>,
    pub base_url: Option<&'request str>,
    pub request_path: &'request str,
    pub original_path: Option<&'request str>,
}

// The validated body every dispatch path reads, whether it ends in a virtual tool or a direct call
pub(super) struct CallBody<'call> {
    pub parts: &'call Parts,
    pub body: JsonMap,
    pub tool_name: &'call str,
    pub arguments: ToolArguments,
}

pub(crate) struct Evaluations(pub Arc<Mutex<Option<LoggingState>>>);

pub(crate) fn hook_context(logger: Option<Arc<dyn RequestLogger>>) -> Context {
    let sink = EvaluationSink(Arc::new(move |data| {
        record_guardrail_evals(data, logger.as_deref())
    }));
    Context::current_with_value(sink)
}

fn logged_request(parts: &Parts) -> (Parts, HookLog, Context) {
    let mut request = parts.clone();
    let slot = HookLog::default();
    request.extensions.insert(slot.clone());
    let logger: Arc<dyn RequestLogger> = Arc::new(Evaluations(Arc::clone(&slot.0)));
    (request, slot, hook_context(Some(logger)))
}

// The direct path skips guardrails, the virtual one runs them; both time a pre-call failure from the call's start
pub(super) struct PreCallOptions(pub bool, pub DateTime<FixedOffset>);

// LiteLLM's pre_call before a tool call: the body is the input, and a failure row uses the input data it keeps
pub(super) async fn run_pre_call<P, L>(
    state: &ToolCallState<P, L>,
    auth: &UserAPIKeyAuth,
    parts: &Parts,
    data: JsonMap,
    options: PreCallOptions,
) -> Result<PreCallOutput, ToolCallFailure>
where
    P: ToolCallDeps,
    L: ToolCallLogs,
{
    let (request, slot, context) = logged_request(parts);
    let input = PreCallInput {
        data,
        request: &request,
        key: auth,
        route_type: RouteType::CallMcpTool,
        version: None,
        model: None,
        skip_guardrails: options.0,
    };
    match state.pre_call.pre_call(input).with_context(context).await {
        Ok(output) => Ok(output),
        Err(error) => {
            let request_data = serde_json::from_value(JsonValue::Object(error.data.clone()))?;
            let pending = slot.0.lock().unwrap_or_else(PoisonError::into_inner).take();
            let log = match pending {
                Some(logging) => state.logs.call_log(logging, &request_data),
                None => state.logs.failure_log(&request_data),
            };
            logged(
                log.as_ref(),
                Err(ToolCallFailure::from_pre_call(error.failure)),
                options.1,
                Some(auth),
                &request_data,
            )
            .await
        }
    }
}

// LiteLLM's call_tool_rest_api: reject, act, parse, then dispatch to a virtual tool or a direct call
pub async fn call_tool_rest_api<P, L>(
    state: &ToolCallState<P, L>,
    auth: &UserAPIKeyAuth,
    request: CallToolRequest<'_>,
) -> ToolListReply
where
    P: ToolCallDeps,
    L: ToolCallLogs,
{
    let body = match parse_body(request.body) {
        Ok(body) => body,
        Err(failure) => return failure.reply(None),
    };
    let list_request = ToolListRequest {
        extensions: Some(&request.parts.extensions),
        query: None,
        header_pairs: request.header_pairs,
        peer: request.peer,
        base_url: request.base_url,
        request_path: request.request_path,
        original_path: request.original_path,
    };
    let facts = match RequestFacts::read(&list_request, &state.network) {
        Ok(facts) => facts,
        Err(error) => return facts_failure(error),
    };
    // reject_disallowed_mcp_client sits outside the try block, so its rejection always propagates
    if let Err(error) = state.ports.reject_client(&facts.raw, auth).await {
        return ToolCallFailure::from_access(error).reply(None);
    }
    let acting = match resolve_acting_auth(None, auth, state.ports.as_ref()).await {
        Ok(acting) => acting,
        Err(error) => {
            let failure = ToolCallFailure::from_access(error);
            failure.log();
            return failure.reply(None);
        }
    };
    match run(state, &acting, &facts, request.parts, body).await {
        Ok(reply) => reply,
        Err(failure) => {
            failure.log();
            failure.reply(Some(&facts))
        }
    }
}

async fn run<P, L>(
    state: &ToolCallState<P, L>,
    auth: &UserAPIKeyAuth,
    facts: &RequestFacts,
    parts: &Parts,
    body: JsonMap,
) -> Result<ToolListReply, ToolCallFailure>
where
    P: ToolCallDeps,
    L: ToolCallLogs,
{
    let tool_name = fields::body_text(&body, "name")?.map(str::to_owned);
    let arguments = fields::body_arguments(&body)?;
    if let Some(name) = tool_name
        .as_deref()
        .filter(|name| virtual_tool::is_virtual_tool(name))
    {
        return virtual_tool::handle_virtual_mcp_tool(
            state,
            auth,
            facts,
            CallBody {
                parts,
                body,
                tool_name: name,
                arguments,
            },
        )
        .await;
    }
    // server_id is validated before name, so a request missing both reports server_id
    let server_id = fields::required_text(&body, "server_id")?;
    let name = fields::required_text(&body, "name")?;
    direct::call_direct(
        state,
        auth,
        facts,
        CallBody {
            parts,
            body,
            tool_name: &name,
            arguments,
        },
        &server_id,
    )
    .await
}

// An empty or malformed JSON body is a 400; LiteLLM's request.json() would surface it as the generic 500
fn parse_body(bytes: &[u8]) -> Result<JsonMap, ToolCallFailure> {
    let value: JsonValue = serde_json::from_slice(bytes)
        .map_err(|_error| ToolCallFailure::bad_request("the request body is not valid JSON"))?;
    match value {
        JsonValue::Object(fields) => Ok(fields),
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::String(_)
        | JsonValue::Array(_) => Err(ToolCallFailure::bad_request(
            "the request body must be a JSON object",
        )),
    }
}

fn facts_failure(error: ToolListError) -> ToolListReply {
    match error {
        ToolListError::Access(access) => ToolCallFailure::from_access(access).reply(None),
        other @ (ToolListError::Fetch(_)
        | ToolListError::Filter(_)
        | ToolListError::AuthDecode(_)
        | ToolListError::Serde(_)
        | ToolListError::Pinned(_)) => ToolCallFailure::Internal {
            error_type: "RequestDecodeError".to_owned(),
            message: other.to_string(),
        }
        .reply(None),
    }
}
