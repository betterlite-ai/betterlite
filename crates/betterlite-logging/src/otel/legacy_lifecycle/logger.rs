use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rust_decimal::prelude::ToPrimitive as _;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::callback_logger::CallbackLogger;
use crate::callback_logger::error::LoggerError;
use crate::callback_logger::event::{LoggerEvent, SuccessCall};
use crate::callback_logger::hook_call::LoggingHookCall;
use crate::fields::payload::StandardLoggingPayload;
use crate::logging_privacy::PrivacySource;
use crate::otel::legacy_attributes::dispatch::CALL_DETAIL_VENDORS;
use crate::otel::legacy_policy::capture::LoggingFlags;
use crate::otel::legacy_policy::error_recording::RecordedException;
use crate::otel::legacy_policy::span_time::SpanTime;
use crate::otel::model::metadata::wire::MetadataMap;
use crate::otel::model::utils::coercion::OtelModelValue;
use crate::spend_bodies::redaction::text_object;

use super::embeddings::{Embedding, SyncEmbeddings};
use super::lifecycle::{DEFAULT_CALLBACK_NAME, LegacyLifecycle, LifecycleCall, LifecycleEvent};

#[derive(Clone, Copy)]
enum Delivery<'call> {
    SyncSuccess,
    AsyncSuccess(Option<&'call SuccessCall>),
    Failure,
}

#[derive(Serialize)]
struct EventKwargs<'event> {
    standard_logging_object: &'event StandardLoggingPayload,
    litellm_params: RequestParams<'event>,
    optional_params: IndexMap<String, Json>,
    #[serde(rename = "standard_callback_dynamic_params")]
    dynamic_params: &'event Json,
    messages: &'event Option<Json>,
    model: &'event str,
    call_type: &'event str,
}

#[derive(Serialize)]
struct RequestParams<'event> {
    metadata: IndexMap<String, Json>,
    litellm_metadata: &'event IndexMap<String, Json>,
    litellm_session_id: &'event str,
    custom_llm_provider: Option<&'event str>,
}

// the legacy OpenTelemetry logger as the callback trait sees it: one event payload per lifecycle call
pub struct LegacyOtelLogger {
    lifecycle: Arc<LegacyLifecycle>,
    privacy: Arc<dyn PrivacySource>,
    callback_name: String,
    sync_embeddings: SyncEmbeddings,
}

impl LegacyOtelLogger {
    #[must_use]
    pub fn new(lifecycle: Arc<LegacyLifecycle>, privacy: Arc<dyn PrivacySource>) -> Self {
        let callback_name = lifecycle
            .callback_name
            .clone()
            .unwrap_or_else(|| DEFAULT_CALLBACK_NAME.to_owned());
        Self {
            lifecycle,
            privacy,
            callback_name,
            sync_embeddings: SyncEmbeddings::default(),
        }
    }

    fn run(&self, event: &LoggerEvent, delivery: Delivery<'_>) -> Result<(), LoggerError> {
        let kind = match delivery {
            Delivery::SyncSuccess | Delivery::AsyncSuccess(_) => LifecycleEvent::Success,
            Delivery::Failure => LifecycleEvent::Failure,
        };
        let kwargs = self.event_kwargs(event)?;
        let response = self.event_response(&event.payload, delivery)?;
        let exception = failure_exception(event, kind == LifecycleEvent::Failure);
        // The success handler may have redacted the call before the live setting changed.
        let already_redacted = matches!(delivery, Delivery::AsyncSuccess(Some(details)) if details.message_logging_redacted);
        let call = LifecycleCall {
            kwargs: &kwargs,
            response: response.as_ref(),
            start_time: event
                .payload
                .start_time
                .to_f64()
                .map_or(SpanTime::Missing, SpanTime::Seconds),
            end_time: event
                .payload
                .end_time
                .to_f64()
                .map_or(SpanTime::Missing, SpanTime::Seconds),
            exception: exception.as_ref(),
            flags: LoggingFlags {
                turn_off_message_logging: self.privacy.current().turn_off_message_logging
                    || (self.reads_call_details() && already_redacted),
                // CustomLogger's deprecated flag defaults to true, and the class never overrides it
                message_logging: true,
            },
        };
        self.lifecycle
            .handle(&call, kind)
            .map_err(|error| LoggerError::Delivery {
                callback: self.callback_name.clone(),
                message: error.to_string(),
            })
    }

    fn event_response(
        &self,
        payload: &StandardLoggingPayload,
        delivery: Delivery<'_>,
    ) -> Result<Option<OtelModelValue>, LoggerError> {
        if self.reads_call_details()
            && matches!(payload.call_type.as_str(), "embedding" | "aembedding")
            && let Some(result) = self.embedding_response(payload, delivery)
        {
            return self.encoded(&result).map(Some);
        }
        payload
            .response
            .as_ref()
            .map(|value| self.encoded(value))
            .transpose()
    }

    fn embedding_response<'call>(
        &self,
        payload: &StandardLoggingPayload,
        delivery: Delivery<'call>,
    ) -> Option<Embedding<'call>> {
        let marker = payload.response.as_ref() == Some(&text_object());
        let supplied = match delivery {
            Delivery::Failure => return None,
            Delivery::SyncSuccess => self.sync_embeddings.take(payload),
            Delivery::AsyncSuccess(Some(call)) if call.message_logging_redacted || marker => {
                Embedding::from_result(&call.response)
            }
            // Excluding the standard payload field leaves the separate callback result visible.
            Delivery::AsyncSuccess(Some(call)) if payload.response.is_none() => {
                Embedding::visible(&call.response)
            }
            Delivery::AsyncSuccess(_) => None,
        };
        supplied.or_else(|| marker.then(|| Embedding::from_payload(payload)))
    }

    // LiteLLM hands its callbacks the request kwargs; the typed event carries the same fields
    fn event_kwargs(&self, event: &LoggerEvent) -> Result<MetadataMap, LoggerError> {
        let mut optional_params = event.payload.model_parameters.clone();
        // The event's stream flag is authoritative even if the parameter snapshot carries a stale value.
        optional_params.insert("stream".to_owned(), Json::Bool(event.stream));
        let mut metadata: IndexMap<String, Json> = self.encoded(&event.payload.metadata)?;
        // Keep computed fields as defaults while preserving the original request's keys and values.
        metadata.extend(event.litellm_metadata.as_ref().clone());
        self.encoded(&EventKwargs {
            standard_logging_object: &event.payload,
            litellm_params: RequestParams {
                metadata,
                litellm_metadata: &event.litellm_metadata,
                litellm_session_id: &event.payload.session_id,
                custom_llm_provider: event.payload.custom_llm_provider.as_deref(),
            },
            optional_params,
            dynamic_params: &event.dynamic_params,
            messages: &event.payload.messages,
            model: &event.payload.model,
            call_type: &event.payload.call_type,
        })
    }

    fn encoded<T, V>(&self, value: &T) -> Result<V, LoggerError>
    where
        T: Serialize,
        V: DeserializeOwned,
    {
        serde_json::to_value(value)
            .and_then(serde_json::from_value)
            .map_err(|error| LoggerError::Delivery {
                callback: self.callback_name.clone(),
                message: error.to_string(),
            })
    }
}

#[async_trait]
impl CallbackLogger for LegacyOtelLogger {
    fn callback_name(&self) -> &str {
        &self.callback_name
    }

    fn logging_hook(&self, call: LoggingHookCall<'_>) -> Result<(), LoggerError> {
        if self.reads_call_details() && matches!(call.call_type, "embedding" | "aembedding") {
            self.sync_embeddings.remember(&call);
        }
        Ok(())
    }

    fn log_success_event(&self, event: &LoggerEvent) -> Result<(), LoggerError> {
        self.run(event, Delivery::SyncSuccess)
    }

    fn log_failure_event(&self, event: &LoggerEvent) -> Result<(), LoggerError> {
        self.run(event, Delivery::Failure)
    }

    fn reads_call_details(&self) -> bool {
        CALL_DETAIL_VENDORS.contains(&self.callback_name.as_str())
    }

    async fn async_log_success_call(
        &self,
        event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        self.run(&event, Delivery::AsyncSuccess(Some(&call)))
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.run(&event, Delivery::AsyncSuccess(None))
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.run(&event, Delivery::Failure)
    }
}

fn failure_exception(event: &LoggerEvent, failure: bool) -> Option<RecordedException> {
    if !failure {
        return None;
    }
    let information = event.payload.error_information.as_ref()?;
    Some(RecordedException {
        type_name: information
            .error_class
            .clone()
            .flatten()
            .unwrap_or_default(),
        message: information
            .error_message
            .clone()
            .flatten()
            .unwrap_or_default(),
        stacktrace: information.traceback.clone().flatten().unwrap_or_default(),
    })
}
