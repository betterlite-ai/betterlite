use std::mem::take;
use std::sync::{Arc, PoisonError};

use crate::app::inference::attempt_logging::AttemptLogging;
use crate::app::inference::router_routing::failure::stream_failure;
use crate::app::inference::sdk_hooks::messages::status_class;
use crate::proxy_logging::deferred_stream::bill_partial_usage;
use async_trait::async_trait;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_create_http::service::{CreateLive, StreamSetup};
use betterlite_core::api::responses_stream_driver::source::{PayloadSource, SourceFailure};
use betterlite_core::api::responses_stream_primitives::{error_fields::StreamErrorObject, failure};
use betterlite_core::stream_log_assembly::responses::logging_usage;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_error::{envelope::WireField, facts::ErrorCode};
use betterlite_logging::fields::usage::project::usage_json;
use betterlite_logging::payload::response::object_or_empty;
use betterlite_logging::prometheus_usage::usage_object::integer;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_redact::secret::Redactor;
use betterlite_router::chat_stream_fallback::{ports::mid_stream_failure, usage::UsageError};
use betterlite_router::responses_stream_fallback::events::classify;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::{GenericStream, error::GenericError};
use futures_util::StreamExt as _;
use opentelemetry::{Context, context::FutureExt as _};
use serde_json::Number;

use super::{Answer, Attempts, Shape, processing::text};
use crate::api::responses_routes::chat::ChatChunks;
use crate::sse_data_generator::types::{FailureType, ItemStream};
use crate::stream_chunks::StreamItem;

pub(crate) struct Events {
    source: Option<Box<dyn PayloadSource>>,
    setup: Arc<StreamSetup>,
    pub(crate) hidden: HiddenParams,
    redactor: Arc<Redactor>,
    generated: String,
    terminal: bool,
    started: bool,
}

impl Events {
    pub(super) fn project(live: CreateLive, redactor: Arc<Redactor>) -> (Answer, Shape) {
        let setup = Arc::new(live.setup);
        let event = Self {
            source: Some(live.source),
            setup: Arc::clone(&setup),
            hidden: HiddenParams::new(),
            redactor,
            generated: String::new(),
            terminal: false,
            started: false,
        };
        (Answer::Events(Box::new(event)), Shape::Stream(setup))
    }

    async fn rejected(&mut self, class: ErrorClass, body: Option<Json>) -> GenericError {
        let text = take(&mut self.generated);
        let meta = class.metadata();
        let eligible = failure::mid_stream_fallback_eligible(&class, Some(meta.status_code));
        let provider = Some(self.setup.custom_llm_provider.as_str());
        let model = &self.setup.model;
        let trigger =
            mid_stream_failure(class.clone(), text.clone(), !self.started, model, provider);
        if let Some(attempts) = Context::current().get::<Arc<Attempts>>() {
            let mut failure = stream_failure(class_message(&class));
            let logging = &attempts.logging;
            let locked = logging.state.lock();
            let started = locked.unwrap_or_else(PoisonError::into_inner).start_time;
            let recorder = AttemptLogging {
                exit: Arc::clone(&attempts.failure),
            };
            recorder.failed(logging, &class, None, started).await;
            failure.status_code = Some(meta.status_code);
            failure.code = meta.openai_code.map(|code| Box::new(ErrorCode::Text(code)));
            failure.error_type = match meta.error_type {
                WireField::Text(value) => FailureType::Text(value),
                WireField::Missing(_) => FailureType::Missing,
                WireField::Null => FailureType::Null,
            };
            failure.body = body.map(Box::new);
            let mut state = attempts.state.lock().await;
            state.failure = Some(failure);
            // The stream adapter loses the original class and its nested walk drops retry headers.
            if eligible && let Some(walk) = state.walk.take() {
                state.pending = Some((walk, (trigger.class, text)));
            }
            return GenericError::from(class);
        }
        GenericError::from(trigger.class)
    }

    async fn observe(&mut self, bytes: Vec<u8>) -> Result<Option<Vec<u8>>, GenericError> {
        let fields: HiddenParams =
            serde_json::from_slice(&bytes).map_err(|error| plain_error(&error.to_string()))?;
        let kind = text(fields.get("type"));
        let context = Context::current();
        let steps = context.get::<Arc<Attempts>>().map(Arc::as_ref);
        if matches!(kind, Some("response.failed" | "error")) {
            let object = error_body(fields, steps).await?;
            let class = failure::map_stream_error_to_exception(
                StreamErrorObject::Mapping(&object),
                &self.setup.model,
                &self.setup.custom_llm_provider,
                &self.redactor,
            );
            return Err(self.rejected(class, Some(Json::Object(object))).await);
        }
        if kind == Some("response.output_text.delta")
            && let Some(delta) = text(fields.get("delta"))
            && self.generated.len().saturating_add(delta.len())
                <= ApiLimits::default().max_json_bytes
        {
            self.generated.push_str(delta);
        }
        let event =
            serde_json::from_slice(&bytes).map_err(|error| plain_error(&error.to_string()))?;
        let class = classify(&event);
        self.terminal |= class.terminal;
        self.started |= !class.pre_output;
        if let Some(attempts) = steps {
            let mut state = attempts.state.lock().await;
            // The replacement owns the lifecycle queue only once it produces a frame.
            if state.failure.take().is_some() {
                state.outputs.clear();
            }
            state.outputs.push_back(bytes.clone());
        }
        Ok(Some(bytes))
    }
}

async fn error_body(
    fields: HiddenParams,
    steps: Option<&Attempts>,
) -> Result<HiddenParams, GenericError> {
    if text(fields.get("type")) != Some("response.failed") {
        return Ok(object_or_empty(fields.get("error")));
    }
    let mut response = object_or_empty(fields.get("response"));
    let error = object_or_empty(response.get("error"));
    if let Some(attempts) = steps
        && let Some(Json::Object(mut usage)) = response.shift_remove("usage")
    {
        if let Ok(chat) = logging_usage(&usage) {
            response.insert("usage".to_owned(), usage_json(&chat));
            let logging = &attempts.logging.state;
            let mut log = logging.lock().unwrap_or_else(PoisonError::into_inner);
            let costs = attempts.failure.costs.as_deref();
            bill_partial_usage(&mut log, costs, &Json::Object(response));
        }
        let mut state = attempts.state.lock().await;
        combine(&mut usage, &state.usage).map_err(|failure| plain_error(&failure.to_string()))?;
        state.usage = usage;
    }
    Ok(error)
}

pub(crate) fn combine(usage: &mut HiddenParams, prior: &HiddenParams) -> Result<(), UsageError> {
    if prior.is_empty() {
        return Ok(());
    }
    let mut combined = HiddenParams::new();
    for key in ["input_tokens", "output_tokens", "total_tokens"] {
        let count = integer(usage.get(key)).unwrap_or_default();
        let earlier = integer(prior.get(key)).unwrap_or_default();
        let field = key.to_owned();
        let Some(sum) = count.checked_add(earlier) else {
            return Err(UsageError::Overflow { field });
        };
        combined.insert(field, Json::Number(Number::from(sum)));
    }
    *usage = combined;
    Ok(())
}

#[async_trait]
impl GenericStream for Events {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        let Some(source) = &mut self.source else {
            return Ok(None);
        };
        let ended = "Responses stream ended before a terminal event";
        let (message, status) = match source.next_payload().await {
            Some(Ok(bytes)) if bytes != b"[DONE]" => return self.observe(bytes).await,
            Some(Err(SourceFailure::Decode(message))) => {
                return Err(GenericError::from(plain_error(&message)));
            }
            Some(Err(SourceFailure::Transport(error))) if !error.is_transport() => {
                return Err(GenericError::from(plain_error(&error.message)));
            }
            Some(Ok(_) | Err(SourceFailure::Transport(_))) | None if self.terminal => {
                return Ok(None);
            }
            Some(Err(SourceFailure::Transport(error))) => (error.message, 503),
            Some(Ok(_)) | None => (ended.to_owned(), 500),
        };
        let class = status_class(status, &message).unwrap_or_else(|| plain_error(&message));
        if self.started {
            return Err(GenericError::from(class));
        }
        Err(self.rejected(class, None).await)
    }

    async fn close(&mut self) {
        self.source = None;
    }

    fn hidden_params(&self) -> HiddenParams {
        self.hidden.clone()
    }

    fn has_buffered_provider_output(&self) -> bool {
        self.started
    }

    fn chunks(&self) -> Option<Vec<Json>> {
        None
    }

    fn messages(&self) -> Option<Vec<Json>> {
        None
    }

    fn model(&self) -> Option<String> {
        Some(self.setup.model.clone())
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "try_stream!'s ? desugaring always calls Into::into to build the yielded Err; ordinary ? elsewhere still uses From::from and stays checked"
)]
pub(in crate::api::responses_routes) fn routed_source(
    mut items: ItemStream,
    attempts: Arc<Attempts>,
) -> Box<dyn PayloadSource> {
    // A lazy fallback may call the executor while the client is reading.
    let context = Context::current_with_value(Arc::clone(&attempts));
    let payloads = async_stream::try_stream! {
        while let Some(item) = items.next().with_context(context.clone()).await {
            if item.is_err() {
                let held = take(&mut attempts.state.lock().await.outputs);
                for payload in held { yield payload; }
            }
            let StreamItem::Bytes(bytes) = item.map_err(|error| SourceFailure::Decode(error.message))? else {
                Err(SourceFailure::Decode("expected a Responses payload".to_owned()))?;
                break;
            };
            let mut state = attempts.state.lock().await;
            let original = if state.whole { None } else { state.outputs.pop_front() };
            drop(state);
            yield original.unwrap_or_else(|| bytes.to_vec());
        }
    };
    Box::new(ChatChunks(payloads.boxed()))
}
