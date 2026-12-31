use std::mem::take;
use std::sync::{Arc, PoisonError};

use crate::app::inference::sdk_hooks::messages::status_class;
use async_trait::async_trait;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_create_http::service::CreateLive;
use betterlite_core::api::responses_stream_driver::source::{PayloadSource, SourceFailure};
use betterlite_core::api::responses_stream_primitives::{
    error_fields::StreamErrorObject,
    failure::{map_stream_error_to_exception, mid_stream_fallback_eligible},
};
use betterlite_error::error::{
    ErrorClass, ErrorContext, class_message,
    details::{MidStreamFallbackDetails, MidStreamStatus},
};
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_redact::secret::Redactor;
use betterlite_router::responses_stream_fallback::events::classify;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericStream, error::GenericError};
use futures_util::StreamExt as _;
use opentelemetry::{Context, context::FutureExt as _};

use super::{Answer, Attempts, Shape, attempt_failed, processing::text};
use crate::sse_data_generator::types::ItemStream;
use crate::stream_chunks::StreamItem;
use betterlite_router::fallback_observations::headers::ATTEMPTED_FALLBACKS_HEADER;

pub(crate) struct Events {
    source: Option<Box<dyn PayloadSource>>,
    model: String,
    provider: String,
    hidden: HiddenParams,
    redactor: Arc<Redactor>,
    generated: String,
    terminal: bool,
    started: bool,
}

impl Events {
    pub(super) fn project(live: CreateLive, redactor: Arc<Redactor>) -> (Answer, Shape) {
        let event = Self {
            source: Some(live.source),
            model: live.setup.model.clone(),
            provider: live.setup.custom_llm_provider.clone(),
            hidden: HiddenParams::new(),
            redactor,
            generated: String::new(),
            terminal: false,
            started: false,
        };
        (
            Answer::Events(Box::new(event)),
            Shape::Stream(Box::new(live.setup)),
        )
    }

    pub(crate) fn outcome(
        mut self: Box<Self>,
        mut hidden: HiddenParams,
        depth: Option<&Json>,
    ) -> GenericOutcome {
        // The generic fallback walker annotates a marker in place of its live stream.
        if let Some(count @ Json::Number(_)) = depth
            && let Some(Json::Object(headers)) = hidden.get_mut("additional_headers")
        {
            headers.insert(ATTEMPTED_FALLBACKS_HEADER.to_owned(), count.clone());
        }
        self.hidden = hidden;
        GenericOutcome::Stream(self)
    }

    async fn rejected(&mut self, class: ErrorClass) -> GenericError {
        let status = class.metadata().status_code;
        let message = class_message(&class);
        let original = GenericError::from(class);
        if let Some(attempts) = Context::current().get::<Arc<Attempts>>() {
            attempt_failed(&attempts.failure, &attempts.logging, &original).await;
        }
        let context = ErrorContext {
            message,
            model: Some(self.model.clone()),
            provider: Some(self.provider.clone()),
            max_retries: None,
            num_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        };
        GenericError::from(ErrorClass::MidStreamFallback(Box::new(
            MidStreamFallbackDetails {
                context,
                original_status: MidStreamStatus(status),
                generated_content: take(&mut self.generated),
                is_pre_first_chunk: !self.started,
            },
        )))
    }

    fn provider_error(&mut self, fields: &HiddenParams) -> Option<ErrorClass> {
        let kind = text(fields.get("type"))?;
        let container = match (kind, fields.get("response")) {
            ("error", _) => fields,
            ("response.failed", Some(Json::Object(response))) => response,
            ("response.output_text.delta", _) => {
                if let Some(Json::Text(delta)) = fields.get("delta")
                    && self.generated.len().saturating_add(delta.len())
                        <= ApiLimits::default().max_json_bytes
                {
                    self.generated.push_str(delta);
                }
                return None;
            }
            _ => return None,
        };
        let object = if let Some(Json::Object(error)) = container.get("error") {
            error
        } else if kind == "error" {
            container
        } else {
            return None;
        };
        let class = map_stream_error_to_exception(
            StreamErrorObject::Mapping(object),
            &self.model,
            &self.provider,
            &self.redactor,
        );
        mid_stream_fallback_eligible(&class, Some(class.metadata().status_code)).then_some(class)
    }

    // Only the router's held lifecycle events and the next output can be pending. Preserve unset fields across its typed round trip.
    async fn observe(&mut self, bytes: Vec<u8>) -> Result<Option<Vec<u8>>, GenericError> {
        let fields =
            serde_json::from_slice(&bytes).map_err(|error| plain_error(&error.to_string()))?;
        if let Some(error) = self.provider_error(&fields) {
            return Err(self.rejected(error).await);
        }
        let event =
            serde_json::from_slice(&bytes).map_err(|error| plain_error(&error.to_string()))?;
        let class = classify(&event);
        self.terminal |= class.terminal;
        self.started |= !class.pre_output;
        if let Some(attempts) = Context::current().get::<Arc<Attempts>>() {
            attempts
                .outputs
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push_back(bytes.clone());
        }
        Ok(Some(bytes))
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
        Err(self.rejected(class).await)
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
        Some(self.model.clone())
    }
}

pub(in crate::api::responses_routes) struct RoutedSource {
    pub(in crate::api::responses_routes) items: ItemStream,
    pub(in crate::api::responses_routes) attempts: Arc<Attempts>,
}

#[async_trait]
impl PayloadSource for RoutedSource {
    async fn next_payload(&mut self) -> Option<Result<Vec<u8>, SourceFailure>> {
        // A lazy fallback may call the executor while the client is reading.
        let context = Context::current_with_value(Arc::clone(&self.attempts));
        let next = self.items.next().with_context(context).await?;
        let bytes = match next {
            Ok(StreamItem::Bytes(bytes)) => bytes,
            Ok(StreamItem::Text(_) | StreamItem::Chunk(_)) => {
                return Some(Err(SourceFailure::Decode(
                    "expected a Responses payload".to_owned(),
                )));
            }
            Err(error) => return Some(Err(SourceFailure::Decode(error.message))),
        };
        let original = self
            .attempts
            .outputs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front();
        if let Some(payload) = original {
            return Some(Ok(payload));
        }
        // A non-streaming fallback supplies the complete response rather than an event.
        let mut event = br#"{"type":"response.completed","response":"#.to_vec();
        event.extend_from_slice(&bytes);
        event.push(b'}');
        Some(Ok(event))
    }
}
