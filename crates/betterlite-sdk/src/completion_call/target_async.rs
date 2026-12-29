use super::error::{CompletionCallError, into_call_error};
use super::retry;
use super::target::{CompletionTarget, supplied_chunk};
use crate::call_setup::RequestMap;
use crate::call_setup::correlation::{CallOutcome, ChatStream};
use crate::call_wrapper::error::CallError;
use crate::call_wrapper::state::LoggingHandle;
use crate::call_wrapper::target::CallTarget;
use crate::completion_request::args::CompletionArgs;
use crate::completion_request::call::{FallbackCall, MockCall, PreparedCompletion};
use crate::completion_request::prepare_acompletion;
use crate::mcp_loop::enrich_prepared;
use async_trait::async_trait;
use betterlite_context::agentic_callback::AgenticCallback;
use betterlite_core::api::chat_agentic_loop::fake_stream::FakeStreamPort;
use betterlite_core::mock;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_openai::completion_chat_bridge::answer::chat_completion_body;
use betterlite_openai::text_completion_response::CompletionResponse;
use betterlite_streaming::provider_chunk_decode::wrapper::StreamWrapper;
use betterlite_streaming::stream_chunk_shaping::creation;
use betterlite_streaming::stream_chunk_shaping::records::JsonValue;
use serde_json::from_value as decode;
use std::iter::from_fn;
use std::{sync::Arc, time::Duration};
pub(crate) mod tail;
const TEXT_COMPLETION_PROVIDERS: [&str; 3] = [
    "text-completion-openai",
    "text-completion-codestral",
    "text-completion-inception",
];
pub struct AsyncCompletionTarget<'ports> {
    pub inner: CompletionTarget<'ports>,
    pub callbacks: &'ports [Arc<dyn AgenticCallback>],
    pub fake_stream: &'ports dyn FakeStreamPort,
}
impl AsyncCompletionTarget<'_> {
    fn async_error(
        &self,
        error: &CompletionCallError,
        model: &str,
        provider: Option<&str>,
    ) -> CallError {
        // The target that failed already shaped this error; reclassifying it would lose its exception type.
        if let CompletionCallError::Call(inner) = error {
            return inner.clone();
        }
        into_call_error(
            error,
            model,
            provider.unwrap_or("openai"),
            &self.inner.redactor,
        )
    }
    pub(crate) async fn sleep_mock_delay(
        &self,
        call: &MockCall,
    ) -> Result<(), CompletionCallError> {
        let Some(value) = &call.mock_delay else {
            return Ok(());
        };
        let parsed = match value {
            Json::Number(number) => number.as_f64(),
            Json::Text(text) => text.parse::<f64>().ok(),
            Json::Null | Json::Bool(_) | Json::List(_) | Json::Object(_) => None,
        };
        let Some(seconds) = parsed else {
            return Err(CompletionCallError::Field {
                field: "mock_delay",
            });
        };
        let duration =
            Duration::try_from_secs_f64(seconds).map_err(|_error| CompletionCallError::Field {
                field: "mock_delay",
            })?;
        self.inner.sleeper.sleep(duration).await;
        Ok(())
    }
    pub(crate) fn convert_text_reply(
        &self,
        provider: Option<&str>,
        outcome: CallOutcome,
    ) -> Result<CallOutcome, CompletionCallError> {
        if !provider.is_some_and(|name| TEXT_COMPLETION_PROVIDERS.contains(&name)) {
            return Ok(outcome);
        }
        let CallOutcome::Response(json) = &outcome else {
            return Ok(outcome);
        };
        if !is_text_completion_body(json) {
            return Ok(outcome);
        }
        let Ok(response) =
            serde_json::from_value::<CompletionResponse>(serde_json::to_value(json)?)
        else {
            return Ok(outcome);
        };
        let created = self.inner.clock.now().timestamp();
        let body = chat_completion_body(&response, created, response.model.as_deref()).map_err(
            |failure| CompletionCallError::Conversion {
                message: failure.message,
            },
        )?;
        Ok(CallOutcome::Response(serde_json::from_slice(&body)?))
    }
    async fn fallbacks_answer(
        &self,
        call: FallbackCall,
        model: &str,
        provider: Option<&str>,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        let outcome = super::fallbacks::run_fallbacks(self, call, logging, self.inner.ids.as_ref())
            .await
            .map_err(|error| self.async_error(&error, model, provider))?;
        if matches!(&outcome, CallOutcome::Response(Json::Null)) {
            return Err(self.async_error(
                &CompletionCallError::NoFallbackResponse,
                model,
                provider,
            ));
        }
        Ok(outcome)
    }
}
#[async_trait]
impl CallTarget for AsyncCompletionTarget<'_> {
    fn name(&self) -> &'static str {
        "acompletion"
    }
    async fn call(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        let args: CompletionArgs = mock_input::parse(&request, self.inner.stream_bytes)
            .map_err(|error| self.async_error(&error, "", None))?;
        let model = args.model.clone().unwrap_or_default();
        let preparing = prepare_acompletion(&args, &self.inner.settings, &self.inner.ports);
        let prepared = Box::pin(preparing)
            .await
            .map_err(|error| self.async_error(&CompletionCallError::from(error), &model, None))?;
        let enriched = enrich_prepared(prepared, &request);
        let provider = provider_of(&enriched).map(str::to_owned);
        let hooked = match enriched {
            PreparedCompletion::Fallbacks(call) => {
                return self
                    .fallbacks_answer(call, &model, provider.as_deref(), logging)
                    .await;
            }
            PreparedCompletion::Mock(call) => {
                self.sleep_mock_delay(&call)
                    .await
                    .map_err(|error| self.async_error(&error, &model, provider.as_deref()))?;
                PreparedCompletion::Mock(call)
            }
            other @ (PreparedCompletion::Dispatch(_)
            | PreparedCompletion::ModelList(_)
            | PreparedCompletion::ResponsesBridge(_)
            | PreparedCompletion::McpLoop(_)) => other,
        };
        let outcome = Box::pin(self.inner.run(hooked, self, true, logging))
            .await
            .map_err(|error| self.async_error(&error, &model, provider.as_deref()))?;
        let converted = self
            .convert_text_reply(provider.as_deref(), outcome)
            .map_err(|error| self.async_error(&error, &model, provider.as_deref()))?;
        tail::agentic(self, converted, &args, provider.as_deref())
            .await
            .map_err(|error| self.async_error(&error, &model, provider.as_deref()))
    }
    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        retry::with_retries(&self.inner, request, logging, self.inner.sleeper).await
    }
}
fn is_text_completion_body(json: &Json) -> bool {
    let Json::Object(fields) = json else {
        return false;
    };
    if matches!(fields.get("object"), Some(Json::Text(object)) if object == "text_completion") {
        return true;
    }
    let Some(Json::List(choices)) = fields.get("choices") else {
        return false;
    };
    !choices.is_empty()
        && choices.iter().all(|choice| {
            matches!(choice, Json::Object(choice_fields)
                if choice_fields.contains_key("text") && !choice_fields.contains_key("message"))
        })
}
pub(crate) fn provider_of(prepared: &PreparedCompletion) -> Option<&str> {
    match prepared {
        PreparedCompletion::Dispatch(call)
        | PreparedCompletion::ResponsesBridge(call)
        | PreparedCompletion::McpLoop(call) => call.custom_llm_provider.as_deref(),
        PreparedCompletion::Mock(call) => call.call.custom_llm_provider.as_deref(),
        PreparedCompletion::Fallbacks(_) | PreparedCompletion::ModelList(_) => None,
    }
}
pub(super) fn mock_stream(model_response: Json) -> CallOutcome {
    CallOutcome::ChatStream(ChatStream {
        model_response,
        json_mode: false,
        converted_from_mock: true,
        additional_headers: AdditionalHeaders::new(),
    })
}
pub(super) async fn chunk_mock(
    mut wrapper: StreamWrapper,
    call: &MockCall,
    supplied: &Json,
    is_async: bool,
) -> Result<CallOutcome, CompletionCallError> {
    let request = &call.call;
    let provider = request.custom_llm_provider.as_deref().unwrap_or("openai");
    let raw: JsonValue = decode(serde_json::to_value(supplied)?)?;
    let delta = supplied_chunk(&mut wrapper, raw, provider, is_async)?;
    let hidden = wrapper.shaper.progress.sent_last_chunk && !wrapper.has_stream_options;
    let closing_chunks = from_fn(|| wrapper.finish());
    let stream = delta.map(Ok).into_iter().chain(closing_chunks);
    let mut chunks = stream.collect::<Result<Vec<_>, _>>()?;
    let messages = decode(serde_json::to_value(&request.messages)?)?;
    let history = wrapper.shaper.chunks;
    let shared = history.first().is_some_and(|chunk| {
        chunk.usage.is_none() && !chunk.hidden_params.contains_key("provider_response_model")
    });
    let closing = chunks.last_mut().filter(|item| item.usage.is_some());
    if let (Some(last), Some(first)) = (closing, history.first()) {
        creation::stamp_served_service_tier(last, first);
    }
    let prompt = if hidden { Some(0) } else { call.prompt_tokens };
    let tier = request.non_default_params.get("service_tier");
    let requested = decode(serde_json::to_value(tier)?)?;
    let usage = mock::chat::stream_usage(history, messages, prompt, requested).await?;
    let price = usage.as_ref().and_then(|counts| counts.cost.clone());
    if let (true, Some(item), Some(cost)) = (shared, chunks.first_mut(), price) {
        item.hidden_params.insert("response_cost".to_owned(), cost);
    }
    if let Some(last) = chunks.last_mut() {
        if hidden {
            let value = decode(serde_json::to_value(&usage)?)?;
            let params = &mut last.hidden_params;
            if let Some(initial) = params.insert("usage".to_owned(), value) {
                params.insert("initial_usage".to_owned(), initial);
            }
        }
        if last.usage.is_some() {
            last.usage = usage;
        }
    }
    Ok(mock_stream(decode(serde_json::to_value(chunks)?)?))
}
pub(super) mod mock_input {
    use super::{CompletionArgs, CompletionCallError, Json, RequestMap};
    use betterlite_config::sections::mock_response::failure::MockError;
    use betterlite_core::mock::chat::MAX_MOCK_CHOICES;
    use bytes::BufMut as _;
    type CallResult<T> = Result<T, CompletionCallError>;
    pub(crate) fn parse(request: &RequestMap, limit: usize) -> CallResult<CompletionArgs> {
        let _mock = select(request, limit)?;
        serde_json::from_value(serde_json::to_value(request)?).map_err(CompletionCallError::from)
    }
    pub(crate) enum Input<'input> {
        Chunk(&'input Json),
        Response(&'input Json),
    }
    pub(crate) fn select(request: &RequestMap, limit: usize) -> CallResult<Option<Input<'_>>> {
        let Some(body @ Json::Object(fields)) = request.get("mock_response") else {
            return Ok(None);
        };
        let stream = fields.get("model_response_stream");
        let object = fields.get("object");
        let mapping = matches!(object, Some(Json::Text(name)) if name == "chat.completion.chunk");
        let Some(chunk) = stream.or(mapping.then_some(body)) else {
            return Ok(None);
        };
        if let Json::Object(data) = chunk
            && let Some(Json::List(choices)) = data.get("choices")
        {
            let count = u32::try_from(choices.len()).unwrap_or(u32::MAX);
            if count > MAX_MOCK_CHOICES {
                return Err(CompletionCallError::Mock(MockError::TooManyChoices {
                    count,
                    limit: MAX_MOCK_CHOICES,
                }));
            }
        }
        serde_json::to_writer(Vec::new().limit(limit).writer(), chunk)
            .map_err(|source| CompletionCallError::MockChunkBytes(limit, source))?;
        Ok(Some(stream.map_or(Input::Response(chunk), Input::Chunk)))
    }
}
