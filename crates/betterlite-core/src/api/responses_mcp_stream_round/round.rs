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
use serde::de::DeserializeOwned;

use crate::api::response_id_traversal::response_id::transcode;
use crate::api::responses_mcp_events::event::StreamEvent;
use crate::api::responses_mcp_followup::records::IdSource;
use crate::api::responses_mcp_results::McpToolResult;
use crate::api::responses_mcp_tool_selection::should_auto_execute_tools;
use crate::api::responses_parameters::mcp_headers::{McpHeaders, extract_mcp_headers};
use crate::api::responses_provider_selection::ParameterMap;
use crate::api::responses_tool_namespaces::values::Fields;

use super::compose::ComposeOps as _;
use super::error::{RoundError, StreamError};
use super::input::{BaseIterator, RoundDeps, RoundInput};
use super::log::RoundLog;
use super::phase::PhaseOps as _;
use super::provider::InitialProvider;
use super::step::{Phase, RoundEvent, RoundStep, SuppliedToolRound};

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

impl ResponsesMcpStreamRound {
    pub fn new(input: RoundInput, deps: RoundDeps) -> Result<Self, RoundError> {
        let params = &input.original_request_params;
        let model = parameter::<String>(params, "model", "a string")?
            .unwrap_or_else(|| String::from("unknown"));
        let custom_llm_provider = parameter::<String>(params, "custom_llm_provider", "a string")?;
        let litellm_call_id = parameter::<String>(params, "litellm_call_id", "a string")?;
        let litellm_trace_id = parameter::<String>(params, "litellm_trace_id", "a string")?;
        let tools = parameter::<Vec<JsonValue>>(params, "tools", "an array")?;
        let headers = extract_mcp_headers(
            params.get("secret_fields"),
            tools.as_deref(),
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
            provider: deps.provider,
            log: deps.log,
            ids: deps.ids,
            mcp_tools_with_litellm_proxy: input.mcp_tools_with_litellm_proxy,
            user_api_key_auth: input.user_api_key_auth,
            original_request_params: input.original_request_params,
            tool_server_map: input.tool_server_map,
            should_auto_execute,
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
            model,
            litellm_metadata: Params::new(),
            custom_llm_provider,
            litellm_call_id,
            litellm_trace_id,
            headers,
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
        })
    }

    // _make_stream_error_event: the pinned error frame and its no-exception fallbacks.
    #[must_use]
    pub fn make_stream_error_event(&self) -> ResponsesAPIStreamingResponse {
        let failure = self.stream_error.as_ref();
        let code = failure.and_then(|error| error.status_code).map_or_else(
            || String::from("internal_error"),
            |status| status.to_string(),
        );
        let message = failure.map_or_else(
            || String::from("MCP gateway stream failed"),
            |error| error.message.clone(),
        );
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

    // The pinned phase machine: every call returns one frame or a transition, never both.
    pub async fn next_step(&mut self) -> Result<RoundStep, RoundError> {
        loop {
            if let Some(step) = self.phase_step().await? {
                return Ok(step);
            }
        }
    }

    // One turn of that machine; a phase change answers None and the caller turns it again.
    async fn phase_step(&mut self) -> Result<Option<RoundStep>, RoundError> {
        match self.phase {
            Phase::InitialResponse => return self.handle_initial_response_phase().await,
            Phase::McpDiscovery => {
                if let Some(event) = self.mcp_discovery_events.pop_front() {
                    return Ok(Some(RoundStep::Emit(RoundEvent::Discovery(event))));
                }
                self.phase = Phase::ContinueInitialResponse;
            }
            Phase::ContinueInitialResponse => return self.process_base_iterator_chunk().await,
            Phase::ToolExecution => {
                if let Some(event) = self.tool_execution_events.pop_front() {
                    return Ok(Some(RoundStep::Emit(RoundEvent::Base(event))));
                }
                self.phase = Phase::Finished;
                return Ok(Some(RoundStep::Finished));
            }
            Phase::Finished => return Ok(Some(RoundStep::Finished)),
        }
        Ok(None)
    }

    // _create_follow_up_iterator's continuation: bank the finished round, then resume the next one.
    pub async fn advance(&mut self, supplied: SuppliedToolRound) -> Result<RoundStep, RoundError> {
        let Some(response) = self.collected_response.clone() else {
            self.phase = Phase::Finished;
            return Ok(self.failure_step());
        };
        self.tool_results = supplied.results;
        self.tool_results_for_response = true;
        self.pending_mcp_call_items
            .extend(supplied.pending_mcp_call_items);
        self.absorb_round(&response);
        if let Some(follow_up) = supplied.follow_up {
            self.base_iterator = Some(BaseIterator::Stream(follow_up));
            self.collected_response = None;
            self.cached_response_id = None;
            self.round_index = self.round_index.saturating_add(1_i64);
            self.phase = Phase::ContinueInitialResponse;
            return self.next_step().await;
        }
        self.base_iterator = None;
        self.stream_error = supplied.failure;
        self.phase = Phase::Finished;
        Ok(self.failure_step())
    }

    // Phase 4's tail: a failed follow-up becomes one error frame, never two.
    fn failure_step(&mut self) -> RoundStep {
        if self.stream_error.is_some() && !self.error_event_emitted {
            self.error_event_emitted = true;
            return RoundStep::Emit(RoundEvent::Base(self.make_stream_error_event()));
        }
        RoundStep::Finished
    }
}

// A constructor parameter read as its declared type; absent or null takes the default.
fn parameter<T>(
    params: &ParameterMap,
    field: &'static str,
    expected: &'static str,
) -> Result<Option<T>, RoundError>
where
    T: DeserializeOwned,
{
    match params.get(field) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(value) => transcode(value)
            .map(Some)
            .map_err(|_error| RoundError::Field { field, expected }),
    }
}
