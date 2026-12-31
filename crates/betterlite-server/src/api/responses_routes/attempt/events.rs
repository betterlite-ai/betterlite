use std::mem::take;
use std::sync::{Arc, atomic::Ordering};

use crate::app::inference::sdk_hooks::messages::status_class;
use async_trait::async_trait;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_create_http::service::{CreateLive, StreamSetup};
use betterlite_core::api::responses_stream_driver::source::{PayloadSource, SourceFailure};
use betterlite_core::api::responses_stream_primitives::{
    error_fields::StreamErrorObject,
    failure::{map_stream_error_to_exception, mid_stream_fallback_eligible},
};
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_redact::secret::Redactor;
use betterlite_router::chat_stream_fallback::ports::mid_stream_failure;
use betterlite_router::responses_stream_fallback::events::classify;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::{GenericStream, error::GenericError};
use futures_util::StreamExt as _;
use opentelemetry::{Context, context::FutureExt as _};

use super::{Answer, Attempts, Shape, attempt_failed, processing::text};
use crate::api::responses_routes::provider::transport::Source;
use crate::sse_data_generator::types::ItemStream;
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

    async fn rejected(&mut self, class: ErrorClass) -> GenericError {
        let setup = &self.setup;
        let text = take(&mut self.generated);
        if let Some(attempts) = Context::current().get::<Arc<Attempts>>() {
            let original = GenericError::from(class.clone());
            attempt_failed(&attempts.failure, &attempts.logging, &original).await;
            attempts.logged.store(true, Ordering::Relaxed);
            if matches!(class, ErrorClass::ContentPolicyViolation(_)) {
                attempts.state.lock().await.pending = Some((class, text));
                return original;
            }
        }
        let provider = Some(setup.custom_llm_provider.as_str());
        let failure = mid_stream_failure(class, text, !self.started, &setup.model, provider);
        GenericError::from(failure.class)
    }

    fn provider_error(&mut self, fields: &HiddenParams) -> Option<ErrorClass> {
        let kind = text(fields.get("type"))?;
        let object = match (kind, fields.get("response")) {
            ("error", _) => {
                if let Some(Json::Object(error)) = fields.get("error") {
                    error
                } else {
                    fields
                }
            }
            ("response.failed", Some(Json::Object(response))) => {
                let Json::Object(error) = response.get("error")? else {
                    return None;
                };
                error
            }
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
        let class = map_stream_error_to_exception(
            StreamErrorObject::Mapping(object),
            &self.setup.model,
            &self.setup.custom_llm_provider,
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
            attempts.state.lock().await.outputs.push_back(bytes.clone());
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
            let original = attempts.state.lock().await.outputs.pop_front();
            // A non-streaming fallback supplies the complete response rather than an event.
            yield original.unwrap_or_else(|| [br#"{"type":"response.completed","response":"#.as_slice(), &bytes, b"}"].concat());
        }
    };
    Box::new(Source(payloads.boxed()))
}
