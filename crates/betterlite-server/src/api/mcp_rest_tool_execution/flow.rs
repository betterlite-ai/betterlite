use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::rest_access::acting::resolve_acting_auth;
use betterlite_mcp::rest_access::error::RestDetail;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::{DateTime, FixedOffset};
use http::request::Parts;

use crate::api::mcp_rest_tools::error::ToolListError;
use crate::api::mcp_rest_tools::facts::RequestFacts;
use crate::api::mcp_rest_tools::flow::ToolListRequest;
use crate::api::mcp_rest_tools::reply::{DetailBody, ToolListReply};
use crate::mcp::hook_payloads::ToolArguments;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::{PreCall as _, PreCallInput, PreCallOutput};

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
    let input = PreCallInput {
        data,
        request: parts,
        key: auth,
        route_type: RouteType::CallMcpTool,
        version: None,
        model: None,
        skip_guardrails: options.0,
    };
    match state.pre_call.pre_call(input).await {
        Ok(output) => Ok(output),
        Err(error) => {
            let request_data = fields::request_data(&error.data)?;
            let log = state.logs.failure_log(&request_data);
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
        Err(message) => return bad_request(message),
    };
    let list_request = ToolListRequest {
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
    if let Err(error) = state.ports.reject_client(&facts.raw, auth) {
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
    let server_id = fields::required_text(&body, "server_id")?.to_owned();
    let name = fields::required_text(&body, "name")?.to_owned();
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
fn parse_body(bytes: &[u8]) -> Result<JsonMap, &'static str> {
    let value: JsonValue =
        serde_json::from_slice(bytes).map_err(|_error| "the request body is not valid JSON")?;
    match value {
        JsonValue::Object(fields) => Ok(fields),
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::String(_)
        | JsonValue::Array(_) => Err("the request body must be a JSON object"),
    }
}

fn bad_request(message: &str) -> ToolListReply {
    ToolListReply::json(
        400,
        &DetailBody {
            detail: &RestDetail::Text(message.to_owned()),
        },
    )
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
