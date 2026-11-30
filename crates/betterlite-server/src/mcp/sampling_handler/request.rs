use betterlite_auth::auth_key_lookup::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_destination::RequestData;
use betterlite_mcp::sampling_convert::messages::convert_messages;
use betterlite_mcp::sampling_convert::openai_wire::{OpenAiMessage, OpenAiTool, OpenAiToolChoice};
use betterlite_mcp::sampling_convert::tools::{convert_tool_choice, convert_tools};
use betterlite_mcp::server_utils::synthetic::{SyntheticMcpRequest, build_synthetic_mcp_request};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde::Serialize;

use super::params::CreateMessageRequestParams;
use super::ports::{SamplingCallError, SamplingPipeline};
use super::wiring::{SamplingContext, SamplingWiring};

const SAMPLING_PATH: &str = "/mcp/sampling/createMessage";

#[must_use]
pub fn build_sampling_request(
    context: &SamplingContext<'_>,
    exclusions: &[String],
) -> SyntheticMcpRequest {
    build_synthetic_mcp_request(
        SAMPLING_PATH,
        context.raw_headers,
        context.client_ip,
        exclusions,
    )
}

#[must_use]
pub fn header_map(request: &SyntheticMcpRequest) -> IndexMap<String, String> {
    let mut headers = IndexMap::new();
    for (raw_name, raw_value) in &request.headers {
        let (Ok(name), Ok(value)) = (
            std::str::from_utf8(raw_name),
            std::str::from_utf8(raw_value),
        ) else {
            continue;
        };
        headers.insert(name.to_owned(), value.to_owned());
    }
    headers
}

// the completion_kwargs dict LiteLLM builds, in its key order, before add_litellm_data_to_request
#[derive(Serialize)]
struct CompletionWire<'wire> {
    model: &'wire str,
    messages: &'wire [OpenAiMessage],
    max_tokens: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop: Option<&'wire [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<&'wire [OpenAiTool]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<OpenAiToolChoice>,
    metadata: Json,
    user: Option<&'wire str>,
}

pub async fn build_completion_data(
    params: &CreateMessageRequestParams,
    model: &str,
    caller: &UserAPIKeyAuth,
    context: &SamplingContext<'_>,
    wiring: &SamplingWiring<'_>,
) -> Result<RequestData, SamplingCallError> {
    let messages = convert_messages(&params.messages, params.system_prompt.as_deref());
    let tools = convert_tools(params.tools.as_deref());
    let stop = params
        .stop_sequences
        .as_deref()
        .filter(|sequences| !sequences.is_empty());
    let wire = CompletionWire {
        model,
        messages: &messages,
        max_tokens: params.max_tokens,
        temperature: params.temperature,
        stop,
        tools: tools.as_deref(),
        tool_choice: convert_tool_choice(params.tool_choice.as_ref()),
        metadata: mcp_metadata(params.metadata.as_ref()),
        user: key_identity(caller).user_id.as_deref(),
    };
    let encoded = serde_json::to_string(&wire).map_err(|error| {
        SamplingCallError::Failed(format!(
            "the completion request could not be encoded: {error}"
        ))
    })?;
    let data: RequestData = serde_json::from_str(&encoded).map_err(|error| {
        SamplingCallError::Failed(format!(
            "the completion request could not be decoded: {error}"
        ))
    })?;
    let request = build_sampling_request(context, wiring.route_exclusions);
    wiring.pipeline.enrich(data, &request, caller).await
}

// metadata takes the mcp_metadata wrapper whole, so the caller's mapping is never edited
fn mcp_metadata(metadata: Option<&IndexMap<String, Json>>) -> Json {
    let Some(given) = metadata.filter(|given| !given.is_empty()) else {
        return Json::Object(IndexMap::new());
    };
    let mut wrapped = IndexMap::new();
    wrapped.insert("mcp_metadata".to_owned(), Json::Object(given.clone()));
    Json::Object(wrapped)
}
