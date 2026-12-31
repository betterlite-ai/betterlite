use std::mem::take;
use std::sync::{Arc, PoisonError};

use crate::app::inference::router_routing::failure::stream_failure;
use crate::app::inference::sdk_hooks::messages::status_class;
use crate::proxy_logging::deferred_stream::bill_partial_usage;
use async_trait::async_trait;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_create_http::service::{CreateLive, StreamSetup};
use betterlite_core::api::responses_stream_driver::source::{PayloadSource, SourceFailure};
use betterlite_core::api::responses_stream_primitives::{error_fields::StreamErrorObject, failure};
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_error::{envelope::WireField, facts::ErrorCode};
use betterlite_logging::payload::response::object_or_empty;
use betterlite_logging::prometheus_usage::usage_object::integer;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_openai::xai_responses::restates_terminal_event;
use betterlite_redact::secret::Redactor;
use betterlite_router::chat_stream_fallback::ports::mid_stream_failure;
use betterlite_router::fallback_observations::headers::ATTEMPTED_FALLBACKS_HEADER;
use betterlite_router::responses_stream_fallback::events::classify;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericStream, error::GenericError};
use futures_util::StreamExt as _;
use opentelemetry::{Context, context::FutureExt as _};
use serde_json::Number;

use super::{Answer, Attempts, Shape, attempt_failed, processing::text};
use crate::api::responses_routes::chat::ChatChunks;
use crate::sse_data_generator::types::{FailureType, ItemStream};
use crate::stream_chunks::StreamItem;

pub(crate) struct Events {
    source: Option<Box<dyn PayloadSource>>,
    setup: Arc<StreamSetup>,
    hidden: HiddenParams,
    redactor: Arc<Redactor>,
    generated: String,
    fresh: bool,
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
            fresh: true,
            terminal: false,
            started: false,
        };
        (Answer::Events(Box::new(event)), Shape::Stream(setup))
    }

    pub(crate) fn outcome(
        mut self: Box<Self>,
        mut hidden: HiddenParams,
        depth: Option<&Json>,
    ) -> GenericOutcome {
        // Nested stream launches use the generic adapter's disposable marker.
        if let Some(count @ Json::Number(_)) = depth
            && let Some(Json::Object(headers)) = hidden.get_mut("additional_headers")
        {
            headers.insert(ATTEMPTED_FALLBACKS_HEADER.to_owned(), count.clone());
        }
        self.hidden = hidden;
        GenericOutcome::Stream(self)
    }

    async fn rejected(&mut self, class: ErrorClass, body: Option<Json>) -> GenericError {
        let setup = &self.setup;
        let text = take(&mut self.generated);
        let meta = class.metadata();
        let eligible = failure::mid_stream_fallback_eligible(&class, Some(meta.status_code));
        if let Some(attempts) = Context::current().get::<Arc<Attempts>>() {
            let original = GenericError::from(class.clone());
            attempt_failed(&attempts.failure, &attempts.logging, &original).await;
            let mut failure = stream_failure(class_message(&class));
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
            if matches!(class, ErrorClass::ContentPolicyViolation(_)) {
                state.pending = Some((class, text));
                return original;
            }
        }
        if !eligible {
            return GenericError::from(class);
        }
        let provider = Some(setup.custom_llm_provider.as_str());
        let failure = mid_stream_failure(class, text, !self.started, &setup.model, provider);
        GenericError::from(failure.class)
    }

    async fn observe(&mut self, bytes: Vec<u8>) -> Result<Option<Vec<u8>>, GenericError> {
        let mut fields: HiddenParams =
            serde_json::from_slice(&bytes).map_err(|error| plain_error(&error.to_string()))?;
        let kind = text(fields.get("type"));
        let failed = kind == Some("response.failed");
        if kind == Some("response.output_text.delta")
            && let Some(delta) = text(fields.get("delta"))
            && self.generated.len().saturating_add(delta.len())
                <= ApiLimits::default().max_json_bytes
        {
            self.generated.push_str(delta);
        }
        let is_error = failed || kind == Some("error");
        self.account(&mut fields, is_error).await?;
        if is_error {
            let object = if failed {
                let response = object_or_empty(fields.get("response"));
                object_or_empty(response.get("error"))
            } else if let Some(Json::Object(error)) = fields.shift_remove("error") {
                error
            } else {
                fields
            };
            let class = failure::map_stream_error_to_exception(
                StreamErrorObject::Mapping(&object),
                &self.setup.model,
                &self.setup.custom_llm_provider,
                &self.redactor,
            );
            return Err(self.rejected(class, Some(Json::Object(object))).await);
        }
        let event =
            serde_json::from_slice(&bytes).map_err(|error| plain_error(&error.to_string()))?;
        let class = classify(&event);
        self.terminal |= class.terminal;
        self.started |= !class.pre_output;
        Ok(Some(bytes))
    }

    async fn account(
        &mut self,
        fields: &mut HiddenParams,
        failed: bool,
    ) -> Result<(), GenericError> {
        let context = Context::current();
        let Some(attempts) = context.get::<Arc<Attempts>>() else {
            return Ok(());
        };
        if failed && let Some(value) = fields.get("response") {
            let logging = &attempts.logging;
            let mut log = logging.lock().unwrap_or_else(PoisonError::into_inner);
            bill_partial_usage(&mut log, attempts.failure.costs.as_deref(), value);
        }
        let mut state = attempts.state.lock().await;
        if restates_terminal_event(fields.get("type"))
            && let Some(Json::Object(response)) = fields.get_mut("response")
            && let Some(Json::Object(usage)) = response.get_mut("usage")
        {
            for key in ["input_tokens", "output_tokens", "total_tokens"] {
                if let (Some(count), Some(prior)) =
                    (integer(usage.get(key)), integer(state.usage.get(key)))
                {
                    let sum = count
                        .checked_add(prior)
                        .ok_or_else(|| plain_error("Responses usage overflow"))?;
                    usage.insert(key.to_owned(), Json::Number(Number::from(sum)));
                }
            }
            if failed {
                state.usage = take(usage);
            }
        }
        if !failed {
            // Held announcements still belong to the primary until its replacement yields.
            if self.fresh {
                state.outputs.clear();
                self.fresh = false;
            }
            let wire =
                serde_json::to_vec(fields).map_err(|error| plain_error(&error.to_string()))?;
            state.outputs.push_back(wire);
        }
        Ok(())
    }
}

#[async_trait]
impl GenericStream for Events {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        let Some(source) = self.source.as_mut() else {
            return Ok(None);
        };
        let (message, status) = match source.next_payload().await {
            Some(Ok(bytes)) if bytes != b"[DONE]" => return self.observe(bytes).await,
            Some(Err(SourceFailure::Decode(message))) => {
                return Err(GenericError::from(plain_error(&message)));
            }
            Some(Err(SourceFailure::Transport(transport))) => {
                if !transport.is_transport() {
                    return Err(GenericError::from(plain_error(&transport.message)));
                }
                if self.terminal {
                    return Ok(None);
                }
                (transport.message, 503)
            }
            Some(Ok(_)) | None if self.terminal => return Ok(None),
            Some(Ok(_)) | None => (
                "Responses stream ended before a terminal event".to_owned(),
                500,
            ),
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

pub(in crate::api::responses_routes) fn routed_source(
    mut items: ItemStream,
    attempts: Arc<Attempts>,
) -> Box<dyn PayloadSource> {
    // A lazy fallback may call the executor while the client is reading.
    let context = Context::current_with_value(Arc::clone(&attempts));
    let payloads = async_stream::try_stream! {
        while let Some(item) = items.next().with_context(context.clone()).await {
            let StreamItem::Bytes(bytes) = item.map_err(|error| SourceFailure::Decode(error.message))? else {
                Err(SourceFailure::Decode("expected a Responses payload".to_owned()))?;
                break;
            };
            let mut state = attempts.state.lock().await;
            let original = if state.whole {None} else {state.outputs.pop_front()};
            drop(state);
            yield original.unwrap_or_else(|| bytes.to_vec());
        }
    };
    Box::new(ChatChunks(payloads.boxed()))
}
