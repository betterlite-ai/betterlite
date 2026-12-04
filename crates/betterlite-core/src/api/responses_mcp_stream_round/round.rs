use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_context::non_default_params::Params;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_event_records::event_types::{
    ErrorEvent, ErrorEventError, Extra,
};
use betterlite_openai::api::responses_event_records::records::{
    KnownResponseEvent, ResponsesAPIStreamingResponse,
};
use betterlite_openai::api::responses_objects::{ResponseOutputItem, ResponsesApiResponse};

use crate::api::responses_mcp_events::event::StreamEvent;
use crate::api::responses_mcp_followup::records::IdSource;
use crate::api::responses_mcp_results::McpToolResult;
use crate::api::responses_mcp_tool_selection::should_auto_execute_tools;
use crate::api::responses_parameters::mcp_headers::{McpHeaders, extract_mcp_headers};
use crate::api::responses_provider_selection::ParameterMap;
use crate::api::responses_tool_namespaces::values::Fields;

use super::error::{RoundError, StreamError};
use super::input::{BaseIterator, RoundDeps, RoundInput};
use super::log::RoundLog;
use super::provider::InitialProvider;
use super::step::Phase;

// Every field the pinned constructor initializes, with the pinned defaults.
#[expect(
    clippy::struct_excessive_bools,
    reason = "the pinned constructor keeps these flags as independent booleans"
)]
pub struct ResponsesMcpStreamRound {
    pub provider: Arc<dyn InitialProvider>,
    pub log: Arc<dyn RoundLog>,
    pub ids: IdSource,
    pub mcp_tools_with_litellm_proxy: Vec<Fields>,
    pub user_api_key_auth: Option<UserAPIKeyAuth>,
    pub original_request_params: ParameterMap,
    pub tool_server_map: BTreeMap<String, String>,
    pub should_auto_execute: bool,
    pub phase: Phase,
    pub finished: bool,
    pub is_async: bool,
    pub mcp_discovery_generated: bool,
    pub mcp_discovery_events: VecDeque<StreamEvent>,
    pub tool_execution_events: VecDeque<ResponsesAPIStreamingResponse>,
    pub base_iterator: Option<BaseIterator>,
    pub collected_response: Option<Box<ResponsesApiResponse>>,
    pub tool_results: Vec<McpToolResult>,
    pub tool_results_for_response: bool,
    pub tool_call_round: i64,
    pub model: String,
    pub litellm_metadata: Params,
    pub custom_llm_provider: Option<String>,
    pub litellm_call_id: Option<String>,
    pub litellm_trace_id: Option<String>,
    pub headers: McpHeaders,
    pub initial_events_emitted: bool,
    pub cached_response_id: Option<String>,
    pub initial_creation_error: Option<StreamError>,
    pub stream_error: Option<StreamError>,
    pub error_event_emitted: bool,
    pub last_sequence_number: i64,
    pub round_index: i64,
    pub output_index_offset: i64,
    pub round_max_output_index: i64,
    pub composed_output: Vec<ResponseOutputItem>,
    pub pending_mcp_call_items: Vec<ResponseOutputItem>,
}

struct ParsedRequest {
    model: String,
    custom_llm_provider: Option<String>,
    litellm_call_id: Option<String>,
    litellm_trace_id: Option<String>,
    headers: McpHeaders,
    should_auto_execute: bool,
}

impl ParsedRequest {
    fn read(input: &RoundInput) -> Result<Self, RoundError> {
        let params = &input.original_request_params;
        let model = text_parameter(params, "model")?.unwrap_or_else(|| String::from("unknown"));
        let custom_llm_provider = text_parameter(params, "custom_llm_provider")?;
        let litellm_call_id = text_parameter(params, "litellm_call_id")?;
        let litellm_trace_id = text_parameter(params, "litellm_trace_id")?;
        let tool_values = json_value_list(params.get("tools"))?;
        let headers = extract_mcp_headers(
            params.get("secret_fields"),
            tool_values.as_deref(),
            &input.client_side_auth_header_name,
        )?;
        let references: Vec<Json> = input
            .mcp_tools_with_litellm_proxy
            .iter()
            .cloned()
            .map(Json::Object)
            .collect();
        let should_auto_execute = should_auto_execute_tools(&references);
        Ok(Self {
            model,
            custom_llm_provider,
            litellm_call_id,
            litellm_trace_id,
            headers,
            should_auto_execute,
        })
    }
}

impl ResponsesMcpStreamRound {
    pub fn new(input: RoundInput, deps: RoundDeps) -> Result<Self, RoundError> {
        let parsed = ParsedRequest::read(&input)?;
        Ok(Self::assemble(input, deps, parsed))
    }

    fn assemble(input: RoundInput, deps: RoundDeps, parsed: ParsedRequest) -> Self {
        Self {
            provider: deps.provider,
            log: deps.log,
            ids: deps.ids,
            mcp_tools_with_litellm_proxy: input.mcp_tools_with_litellm_proxy,
            user_api_key_auth: input.user_api_key_auth,
            original_request_params: input.original_request_params,
            tool_server_map: input.tool_server_map,
            should_auto_execute: parsed.should_auto_execute,
            phase: Phase::InitialResponse,
            finished: false,
            is_async: true,
            mcp_discovery_generated: true,
            mcp_discovery_events: VecDeque::from(input.mcp_events),
            tool_execution_events: VecDeque::new(),
            base_iterator: input.base_iterator,
            collected_response: None,
            tool_results: Vec::new(),
            tool_results_for_response: false,
            tool_call_round: 0_i64,
            model: parsed.model,
            litellm_metadata: Params::new(),
            custom_llm_provider: parsed.custom_llm_provider,
            litellm_call_id: parsed.litellm_call_id,
            litellm_trace_id: parsed.litellm_trace_id,
            headers: parsed.headers,
            initial_events_emitted: false,
            cached_response_id: None,
            initial_creation_error: None,
            stream_error: None,
            error_event_emitted: false,
            last_sequence_number: 0_i64,
            round_index: 0_i64,
            output_index_offset: 0_i64,
            round_max_output_index: -1_i64,
            composed_output: Vec::new(),
            pending_mcp_call_items: Vec::new(),
        }
    }

    // max(len(response.output), _round_max_output_index + 1)
    #[must_use]
    pub fn round_output_width(&self, response: &ResponsesApiResponse) -> i64 {
        let listed = i64::try_from(response.output.len()).unwrap_or(i64::MAX);
        listed.max(self.round_max_output_index.saturating_add(1_i64))
    }

    // _follow_up_pending: the current round's tool calls were executed.
    #[must_use]
    pub fn follow_up_pending(&self) -> bool {
        self.collected_response.is_some() && self.tool_results_for_response
    }

    // _make_stream_error_event: the pinned error frame and its no-exception fallbacks.
    #[must_use]
    pub fn make_stream_error_event(&self) -> ResponsesAPIStreamingResponse {
        let (code, message) = match &self.stream_error {
            Some(error) => (
                match error.status_code {
                    Some(status) => status.to_string(),
                    None => String::from("internal_error"),
                },
                error.message.clone(),
            ),
            None => (
                String::from("internal_error"),
                String::from("MCP gateway stream failed"),
            ),
        };
        ResponsesAPIStreamingResponse::Known(Box::new(KnownResponseEvent::Error(ErrorEvent {
            sequence_number: self.last_sequence_number.saturating_add(1_i64),
            error: ErrorEventError {
                r#type: String::from("mcp_gateway_error"),
                code,
                message,
                param: None,
            },
            extra: Extra::new(),
        })))
    }
}

fn text_parameter(
    params: &ParameterMap,
    field: &'static str,
) -> Result<Option<String>, RoundError> {
    match params.get(field) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Text(text)) => Ok(Some(text.clone())),
        Some(
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_),
        ) => Err(RoundError::Field {
            field,
            expected: "a string",
        }),
    }
}

fn json_value_list(value: Option<&JsonValue>) -> Result<Option<Vec<JsonValue>>, RoundError> {
    match value {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Array(items)) => Ok(Some(items.clone())),
        Some(
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Text(_) | JsonValue::Object(_),
        ) => Err(RoundError::Field {
            field: "tools",
            expected: "an array",
        }),
    }
}
