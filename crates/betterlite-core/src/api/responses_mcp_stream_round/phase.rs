use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;

use crate::api::responses_handler::streams::AsyncResponsesEventStream;
use crate::api::responses_mcp_tool_selection::extract_tool_calls_from_response;
use crate::api::responses_provider_selection::ParameterMap;
use crate::api::responses_stream_hooks::events::{nested_response, nested_response_mut};

use super::error::{RoundError, StreamError};
use super::events::has_type;
use super::input::BaseIterator;
use super::log::{RoundDiagnostic, RoundLevel};
use super::provider::{InitialAnswer, ProviderStream};
use super::round::ResponsesMcpStreamRound;
use super::step::{Composition, Phase, RoundEvent, RoundStep};

impl ResponsesMcpStreamRound {
    // The pinned phase machine: every call returns one frame or a transition, never both.
    pub async fn next_step(&mut self) -> Result<RoundStep, RoundError> {
        loop {
            match self.phase {
                Phase::InitialResponse => {
                    if let Some(step) = self.handle_initial_response_phase().await? {
                        return Ok(step);
                    }
                }
                Phase::McpDiscovery => match self.mcp_discovery_events.pop_front() {
                    Some(event) => return Ok(RoundStep::Emit(RoundEvent::Discovery(event))),
                    None => self.phase = Phase::ContinueInitialResponse,
                },
                Phase::ContinueInitialResponse => {
                    if let Some(step) = self.process_base_iterator_chunk().await? {
                        return Ok(step);
                    }
                }
                Phase::ToolExecution => match self.tool_execution_events.pop_front() {
                    Some(event) => return Ok(RoundStep::Emit(RoundEvent::Base(event))),
                    None => {
                        self.phase = Phase::Finished;
                        return Ok(RoundStep::Finished);
                    }
                },
                Phase::Finished => return Ok(RoundStep::Finished),
            }
        }
    }

    // _handle_initial_response_phase (L517-L577).
    async fn handle_initial_response_phase(&mut self) -> Result<Option<RoundStep>, RoundError> {
        if self.base_iterator.is_none() {
            self.create_initial_response_iterator().await;
        }
        let Some(mut base) = self.base_iterator.take() else {
            if self.mcp_discovery_events.is_empty() {
                self.phase = Phase::Finished;
                return Ok(Some(RoundStep::Finished));
            }
            self.phase = Phase::McpDiscovery;
            return Ok(None);
        };
        let mut keep_base = true;
        let outcome = match &mut base {
            BaseIterator::Stream(stream) => self.pull_initial_event(stream.as_mut()).await,
            BaseIterator::Complete(response) => {
                let response = Box::new(response.as_ref().clone());
                let step = self.start_tool_round(response);
                keep_base = match &step {
                    RoundStep::Emit(_) | RoundStep::ExecuteTools(_) => true,
                    RoundStep::Finished => !self.should_auto_execute,
                };
                Ok(Some(step))
            }
        };
        if keep_base {
            self.base_iterator = Some(base);
        }
        outcome
    }

    async fn pull_initial_event(
        &mut self,
        stream: &mut dyn AsyncResponsesEventStream<Error = StreamError>,
    ) -> Result<Option<RoundStep>, RoundError> {
        let Some(event) = stream.next_event().await else {
            return Ok(Some(self.finish_stream_round()));
        };
        let mut event = event?;
        self.cache_initial_response_id(&event);
        if !self.initial_events_emitted && has_type(&event, "response.output_item.added")? {
            self.initial_events_emitted = true;
            self.phase = Phase::McpDiscovery;
        }
        self.compose_step(event)
    }

    fn cache_initial_response_id(&mut self, event: &ResponsesAPIStreamingResponse) {
        if self.cached_response_id.is_some() {
            return;
        }
        let Some(response) = nested_response(event) else {
            return;
        };
        let id = response.id.clone();
        self.cached_response_id = Some(id.clone());
        self.log.record(RoundDiagnostic {
            level: RoundLevel::Debug,
            message: format!("Cached response ID: {id}"),
        });
    }

    // _process_base_iterator_chunk (L655-L685).
    async fn process_base_iterator_chunk(&mut self) -> Result<Option<RoundStep>, RoundError> {
        let Some(mut base) = self.base_iterator.take() else {
            return Ok(Some(self.finish_stream_round()));
        };
        let next = match &mut base {
            BaseIterator::Stream(stream) => stream.next_event().await,
            BaseIterator::Complete(_) => None,
        };
        self.base_iterator = Some(base);
        let Some(event) = next else {
            return Ok(Some(self.finish_stream_round()));
        };
        let mut event = event?;
        self.repair_response_id(&mut event);
        self.compose_step(event)
    }

    // Phase 1 and phase 3 end: a completed round already moved to tool_execution, so the stream ends here.
    fn finish_stream_round(&mut self) -> RoundStep {
        self.phase = Phase::Finished;
        RoundStep::Finished
    }

    // A whole ResponsesAPIResponse as the base: auto-execution collects it, and a round without
    // tool calls ends the stream with no follow-up, as the pinned phase 4 does.
    fn start_tool_round(&mut self, response: Box<ResponsesApiResponse>) -> RoundStep {
        if !self.should_auto_execute {
            self.phase = Phase::Finished;
            return RoundStep::Finished;
        }
        self.collected_response = Some(response.clone());
        if extract_tool_calls_from_response(&response).is_empty() {
            self.tool_results_for_response = false;
            self.phase = Phase::Finished;
            return RoundStep::Finished;
        }
        self.phase = Phase::ToolExecution;
        RoundStep::ExecuteTools(response)
    }

    // Phase 3: a later response event takes the first cached id and rewrites any other.
    fn repair_response_id(&mut self, event: &mut ResponsesAPIStreamingResponse) {
        let Some(response) = nested_response(event) else {
            return;
        };
        let current = response.id.clone();
        match self.cached_response_id.clone() {
            None => {
                if !current.is_empty() {
                    self.cached_response_id = Some(current);
                }
            }
            Some(cached) => {
                if cached.is_empty() || current == cached {
                    return;
                }
                self.log.record(RoundDiagnostic {
                    level: RoundLevel::Debug,
                    message: format!("Updating response ID from {current} to {cached}"),
                });
                if let Some(response) = nested_response_mut(event) {
                    response.id = cached;
                }
            }
        }
    }

    fn compose_step(
        &mut self,
        event: ResponsesAPIStreamingResponse,
    ) -> Result<Option<RoundStep>, RoundError> {
        match self.compose_round_chunk(event)? {
            Composition::Emit(event) => Ok(Some(RoundStep::Emit(RoundEvent::Base(*event)))),
            Composition::ExecuteTools(response) => Ok(Some(RoundStep::ExecuteTools(response))),
            Composition::Suppressed => Ok(None),
        }
    }

    // _create_initial_response_iterator (L687-L729).
    async fn create_initial_response_iterator(&mut self) {
        let mut params = self.original_request_params.clone();
        params.insert(String::from("stream"), JsonValue::Bool(true));
        let tools_count = tool_count(&params);
        self.log.record(RoundDiagnostic {
            level: RoundLevel::Debug,
            message: format!("Making LLM call with {tools_count} tools"),
        });
        match self.provider.create_initial(&params).await {
            Ok(InitialAnswer::Stream(stream)) => self.install_initial_stream(stream),
            Ok(InitialAnswer::Complete(_response)) => self.record_non_streaming(),
            Err(error) => self.record_initial_error(&error),
        }
    }

    fn install_initial_stream(&mut self, stream: ProviderStream) {
        if let Some(model) = stream.model {
            self.model = model;
        }
        if let Some(metadata) = stream.litellm_metadata {
            self.litellm_metadata = metadata;
        }
        if let Some(provider) = stream.custom_llm_provider {
            self.custom_llm_provider = Some(provider);
        }
        self.log.record(RoundDiagnostic {
            level: RoundLevel::Debug,
            message: format!("Created base iterator: {}", stream.label),
        });
        self.base_iterator = Some(BaseIterator::Stream(stream.stream));
    }

    fn record_non_streaming(&mut self) {
        self.log.record(RoundDiagnostic {
            level: RoundLevel::Warning,
            message: String::from("Got non-streaming response: ResponsesAPIResponse"),
        });
        self.base_iterator = None;
        self.phase = Phase::Finished;
    }

    fn record_initial_error(&mut self, error: &StreamError) {
        self.log.record(RoundDiagnostic {
            level: RoundLevel::Error,
            message: format!(
                "Error creating initial response iterator: {}",
                error.message
            ),
        });
        self.log.record(RoundDiagnostic {
            level: RoundLevel::Traceback,
            message: error.message.clone(),
        });
        self.base_iterator = None;
        self.initial_creation_error = Some(error.clone());
        self.stream_error = Some(error.clone());
    }
}

// len(params["tools"]) as the pinned f-string sees it, and 0 when tools is absent or empty.
fn tool_count(params: &ParameterMap) -> usize {
    match params.get("tools") {
        Some(JsonValue::Array(items)) => items.len(),
        None
        | Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Text(_)
            | JsonValue::Object(_),
        ) => 0,
    }
}
