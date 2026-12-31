use std::sync::{Arc, PoisonError};

use crate::app::inference::sdk_hooks::messages::status_class;
use async_trait::async_trait;
use betterlite_core::api::responses_create_http::service::CreateLive;
use betterlite_core::api::responses_stream_driver::source::{PayloadSource, SourceFailure};
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_router::chat_stream_fallback::ports::mid_stream_failure;
use betterlite_router::responses_stream_fallback::events::classify;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericStream, error::GenericError};
use futures_util::StreamExt as _;
use opentelemetry::{Context, context::FutureExt as _};

use super::Attempts;
use crate::sse_data_generator::types::ItemStream;
use crate::stream_chunks::StreamItem;

pub(crate) struct Events {
    source: Option<Box<dyn PayloadSource>>,
    model: String,
    provider: String,
    hidden: HiddenParams,
    terminal: bool,
    started: bool,
}

impl From<CreateLive> for Events {
    fn from(live: CreateLive) -> Self {
        Self {
            source: Some(live.source),
            model: live.setup.model,
            provider: live.setup.custom_llm_provider,
            hidden: HiddenParams::new(),
            terminal: false,
            started: false,
        }
    }
}

impl Events {
    pub(crate) fn outcome(mut self: Box<Self>, hidden: HiddenParams) -> GenericOutcome {
        if let Some(attempts) = Context::current().get::<Arc<Attempts>>()
            && let Some(kept) = attempts
                .kept
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_mut()
        {
            kept.stream_headers.clone_from(&hidden);
        }
        self.hidden = hidden;
        GenericOutcome::Stream(self)
    }

    fn failure(&self, message: &str, status: u16) -> GenericError {
        let class = status_class(status, message).unwrap_or_else(|| plain_error(message));
        if self.started {
            return GenericError::from(class);
        }
        let failure = mid_stream_failure(
            class,
            String::new(),
            true,
            &self.model,
            Some(&self.provider),
        );
        GenericError::from(failure.class)
    }

    // Only the held lifecycle events and the next output can be pending while the router re-encodes the provider's output dictionaries.
    fn observe(&mut self, bytes: &[u8]) -> Result<(), GenericError> {
        let event =
            serde_json::from_slice(bytes).map_err(|error| plain_error(&error.to_string()))?;
        let class = classify(&event);
        self.terminal |= class.terminal;
        self.started |= !class.pre_output;
        if let Some(attempts) = Context::current().get::<Arc<Attempts>>() {
            let mut fields: HiddenParams =
                serde_json::from_slice(bytes).map_err(|error| plain_error(&error.to_string()))?;
            let output = if let Some(Json::Object(mut response)) = fields.shift_remove("response") {
                response.shift_remove("output")
            } else {
                None
            };
            attempts
                .outputs
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push_back(output);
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
        match source.next_payload().await {
            Some(Ok(bytes)) if bytes != b"[DONE]" => {
                self.observe(&bytes)?;
                Ok(Some(bytes))
            }
            Some(Err(SourceFailure::Decode(message))) => {
                Err(GenericError::from(plain_error(&message)))
            }
            Some(Err(SourceFailure::Transport(transport))) => {
                if !transport.is_transport() {
                    return Err(GenericError::from(plain_error(&transport.message)));
                }
                if self.terminal {
                    return Ok(None);
                }
                Err(self.failure(&transport.message, 503))
            }
            Some(Ok(_)) | None if self.terminal => Ok(None),
            Some(Ok(_)) | None => {
                Err(self.failure("Responses stream ended before a terminal event", 500))
            }
        }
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
            Ok(StreamItem::Bytes(bytes)) => bytes.to_vec(),
            Ok(StreamItem::Text(text)) => text.into_bytes(),
            Ok(StreamItem::Chunk(_)) => {
                return Some(Err(SourceFailure::Decode(
                    "expected a Responses payload".to_owned(),
                )));
            }
            Err(error) => return Some(Err(SourceFailure::Decode(error.message))),
        };
        let output = self
            .attempts
            .outputs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front();
        if let Some(original) = output.flatten()
            && let Ok(mut fields) = serde_json::from_slice::<HiddenParams>(&bytes)
            && let Some(Json::Object(response)) = fields.get_mut("response")
        {
            response.insert("output".to_owned(), original);
            return Some(
                serde_json::to_vec(&fields)
                    .map_err(|error| SourceFailure::Decode(error.to_string())),
            );
        }
        Some(Ok(bytes))
    }
}
