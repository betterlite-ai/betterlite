use super::error::{CompletionCallError, into_call_error};
use super::request::mock_usage;
use super::retry;
use super::target::CompletionTarget;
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
use betterlite_core::mock::chat::{assembled_usage, stream_cost};
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::source::CatalogStore;
use betterlite_openai::completion_chat_bridge::answer::chat_completion_body;
use betterlite_openai::text_completion_response::CompletionResponse;
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use betterlite_streaming::provider_chunk_decode::wrapper::StreamWrapper;
use betterlite_streaming::stream_chunk_shaping::creation;
use betterlite_streaming::stream_chunk_shaping::records::{self, StreamChunk, Usage};
use betterlite_streaming::stream_chunk_shaping::usage_totals::calculate_total_usage;
use serde_json::from_value as decode;
use std::{sync::Arc, time::Duration};
use tokio::task::JoinSet;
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
        let args = CompletionArgs::bounded(&request, self.inner.stream_bytes)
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
pub(super) async fn chunk_mock(
    mut wrapper: StreamWrapper,
    call: &MockCall,
    supplied: &Json,
    acompletion: bool,
) -> Result<CallOutcome, CompletionCallError> {
    let provider = call.call.custom_llm_provider.as_deref().unwrap_or("openai");
    let raw = decode(serde_json::to_value(supplied)?)?;
    let delta = supplied_chunk(&mut wrapper, raw, provider, acompletion)?;
    let hidden = wrapper.shaper.progress.sent_last_chunk && !wrapper.has_stream_options;
    let tail = std::iter::from_fn(|| wrapper.finish());
    let stream = delta.map(Ok).into_iter().chain(tail);
    let mut chunks = stream.collect::<Result<Vec<_>, _>>()?;
    let history = wrapper.shaper.chunks;
    let shared = history.first().is_some_and(|chunk| {
        chunk.usage.is_none() && !chunk.hidden_params.contains_key("provider_response_model")
    });
    let closing = chunks.last_mut().filter(|item| item.usage.is_some());
    if let (Some(last), Some(first)) = (closing, history.first()) {
        creation::stamp_served_service_tier(last, first);
    }
    let prompt = if hidden { Some(0) } else { call.prompt_tokens };
    let usage = priced_usage(history, call, prompt).await?;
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
    Ok(CallOutcome::ChatStream(ChatStream {
        model_response: decode(serde_json::to_value(chunks)?)?,
        json_mode: false,
        converted_from_mock: true,
        additional_headers: AdditionalHeaders::new(),
    }))
}
fn supplied_chunk(
    wrapper: &mut StreamWrapper,
    raw: records::JsonValue,
    provider: &str,
    asynchronous: bool,
) -> Result<Option<StreamChunk>, CompletionCallError> {
    let mut visible = wrapper.push(&ProviderChunk::Json(Box::new(raw)))?;
    if provider != "openai" {
        wrapper.shaper.model = format!("{provider}/{}", wrapper.shaper.model);
    }
    let history = &wrapper.shaper.chunks;
    let reported = history.first().and_then(|chunk| chunk.usage.as_ref());
    if let (Some(item), Some(usage)) = (&mut visible, reported) {
        item.model.clone_from(&wrapper.shaper.model);
        if item.choices.is_empty() {
            item.choices.push(records::StreamChoice::default());
        }
        if !asynchronous && !item.hidden_params.contains_key("usage") {
            let hidden = serde_json::from_value(serde_json::to_value(usage)?)?;
            item.hidden_params.insert("usage".to_owned(), hidden);
        }
    }
    Ok(visible)
}
type Priced = Result<Option<Usage>, CompletionCallError>;
async fn priced_usage(history: Vec<StreamChunk>, call: &MockCall, prompt: Option<i64>) -> Priced {
    let messages: Vec<_> = decode(serde_json::to_value(&call.call.messages)?)?;
    let tier = call.call.non_default_params.get("service_tier");
    let requested: Option<String> = decode(serde_json::to_value(tier)?)?;
    let mut jobs = JoinSet::new();
    jobs.spawn_blocking(move || {
        let catalog = CatalogStore::bundled();
        let Some(mut usage) = assembled_usage(&history, &messages, prompt, &catalog.load()) else {
            return Ok(history.first().map(|_| calculate_total_usage(&history)));
        };
        if let (None, Some(first)) = (usage.cost, history.first())
            && let Some(view) = mock_usage(&usage)
        {
            usage.cost = stream_cost(first, &view, catalog, requested.as_deref())?;
        }
        Ok(Some(decode(serde_json::to_value(usage)?)?))
    });
    let result = jobs.join_next().await.and_then(Result::ok);
    result.unwrap_or(Ok(None))
}
