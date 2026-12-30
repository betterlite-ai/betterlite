use super::error::{CompletionCallError, into_call_error};
use super::retry;
use super::target::CompletionTarget;
use super::{mock_pricing, request};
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
use betterlite_core::mock::chat::assembled_usage as assemble;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::request_pricing::entry::{build_custom_pricing_entry, router_deployment_id};
use betterlite_models::source::CatalogStore;
use betterlite_openai::completion_chat_bridge::answer::chat_completion_body;
use betterlite_openai::text_completion_response::CompletionResponse;
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use betterlite_streaming::provider_chunk_decode::wrapper::StreamWrapper as Wrap;
use betterlite_streaming::stream_chunk_shaping::records::{self, JsonValue, StreamChunk as Chunk};
use betterlite_streaming::stream_chunk_shaping::{creation, usage_totals::calculate_total_usage};
use std::iter::from_fn;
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
        request::validate_mock(&request, self.inner.stream_bytes)
            .map_err(|error| self.async_error(&error, "", None))?;
        let encoded = serde_json::to_value(&request)
            .map_err(|error| self.async_error(&CompletionCallError::from(error), "", None))?;
        let args: CompletionArgs = serde_json::from_value(encoded)
            .map_err(|error| self.async_error(&CompletionCallError::from(error), "", None))?;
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
type Chat = Result<CallOutcome, CompletionCallError>;
pub(super) async fn chunk_mock(mut api: Wrap, call: &MockCall, raw: &Json, is_async: bool) -> Chat {
    let provider = call.call.custom_llm_provider.as_deref().unwrap_or("openai");
    let source = serde_json::from_value(serde_json::to_value(raw)?)?;
    let delta = supplied_chunk(&mut api, source, provider, is_async)?;
    let hidden = api.shaper.progress.sent_last_chunk && !api.has_stream_options;
    let stream = delta.map(Ok).into_iter().chain(from_fn(|| api.finish()));
    let mut chunks = stream.collect::<Result<Vec<_>, _>>()?;
    let history = api.shaper.chunks;
    let shared = history.first().is_some_and(|chunk| {
        chunk.usage.is_none() && !chunk.hidden_params.contains_key("provider_response_model")
    });
    let closing = chunks.last_mut().filter(|item| item.usage.is_some());
    if let (Some(last), Some(first)) = (closing, history.first()) {
        creation::stamp_served_service_tier(last, first);
    }
    let usage = bill_usage(history, call, hidden, provider).await?;
    let price = usage.as_ref().and_then(|counts| counts.cost.clone());
    if let (true, Some(item), Some(cost)) = (shared, chunks.first_mut(), price) {
        item.hidden_params.insert("response_cost".to_owned(), cost);
    }
    if let Some(last) = chunks.last_mut() {
        if hidden {
            let value = serde_json::from_value(serde_json::to_value(&usage)?)?;
            if let Some(old) = last.hidden_params.insert("usage".to_owned(), value) {
                last.hidden_params.insert("initial_usage".to_owned(), old);
            }
        } else {
            last.usage = usage.filter(|_| last.usage.is_some());
        }
    }
    Ok(CallOutcome::ChatStream(ChatStream {
        model_response: serde_json::from_value(serde_json::to_value(chunks)?)?,
        json_mode: false,
        converted_from_mock: true,
        additional_headers: AdditionalHeaders::new(),
    }))
}
type Visible = Result<Option<Chunk>, CompletionCallError>;
fn supplied_chunk(state: &mut Wrap, raw: JsonValue, provider: &str, is_async: bool) -> Visible {
    let mut visible = state.push(&ProviderChunk::Json(Box::new(raw)))?;
    if provider != "openai" {
        state.shaper.model = format!("{provider}/{}", state.shaper.model);
    }
    let first = state.shaper.chunks.first();
    if let (Some(item), Some(usage)) = (&mut visible, first.and_then(|row| row.usage.as_ref())) {
        item.model.clone_from(&state.shaper.model);
        if item.choices.is_empty() {
            item.choices.push(records::StreamChoice::default());
        }
        if !is_async && !item.hidden_params.contains_key("usage") {
            let hidden = serde_json::from_value(serde_json::to_value(usage)?)?;
            item.hidden_params.insert("usage".to_owned(), hidden);
        }
    }
    Ok(visible)
}
type Priced = Result<Option<records::Usage>, CompletionCallError>;
async fn bill_usage(history: Vec<Chunk>, call: &MockCall, hidden: bool, provider: &str) -> Priced {
    let prompt = if hidden { Some(0) } else { call.prompt_tokens };
    let messages: Vec<_> = serde_json::from_value(serde_json::to_value(&call.call.messages)?)?;
    let requested = call.call.non_default_params.get("service_tier");
    let tier: Option<String> = serde_json::from_value(serde_json::to_value(requested)?)?;
    let mut rates = build_custom_pricing_entry(provider, &call.call.kwargs, None);
    if router_deployment_id(&call.call.kwargs).is_ok_and(|id| id.is_some())
        && let Some(Json::Object(info)) = call.call.kwargs.get("model_info")
    {
        rates.extend(build_custom_pricing_entry(provider, info, None));
    }
    let mut jobs = JoinSet::new();
    jobs.spawn_blocking(move || {
        let store = CatalogStore::bundled();
        let Some(mut usage) = assemble(&history, (&messages, prompt), &store.load()) else {
            return Ok(history.first().map(|_| calculate_total_usage(&history)));
        };
        if let (None, Some(first)) = (usage.cost, history.first()) {
            let tiers = serde_json::from_value(serde_json::to_value(rates.get("tiered_pricing"))?)?;
            let record = serde_json::from_value(serde_json::to_value(rates)?)?;
            mock_pricing::price(&mut usage, first, &store, (tier.as_deref(), record, tiers))?;
        }
        Ok(Some(serde_json::from_value(serde_json::to_value(usage)?)?))
    });
    jobs.join_next()
        .await
        .and_then(Result::ok)
        .unwrap_or(Ok(None))
}
