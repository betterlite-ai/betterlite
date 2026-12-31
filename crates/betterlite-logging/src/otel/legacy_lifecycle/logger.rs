use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rust_decimal::prelude::ToPrimitive as _;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Number;

use crate::callback_logger::CallbackLogger;
use crate::callback_logger::error::LoggerError;
use crate::callback_logger::event::{LoggerEvent, SuccessCall};
use crate::fields::payload::StandardLoggingPayload;
use crate::logging_privacy::PrivacySource;
use crate::otel::legacy_policy::capture::LoggingFlags;
use crate::otel::legacy_policy::error_recording::RecordedException;
use crate::otel::legacy_policy::span_time::SpanTime;
use crate::otel::model::metadata::wire::MetadataMap;
use crate::otel::model::utils::coercion::OtelModelValue;
use crate::payload::response::{object_field, object_or_empty, response_model_name};
use crate::spend_bodies::redaction::text_object;

use super::lifecycle::{DEFAULT_CALLBACK_NAME, LegacyLifecycle, LifecycleCall, LifecycleEvent};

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
        }
    }

    fn run(
        &self,
        event: &LoggerEvent,
        kind: LifecycleEvent,
        result: Option<&Json>,
    ) -> Result<(), LoggerError> {
        let kwargs = self.event_kwargs(event)?;
        let response = self.event_response(&event.payload, kind, result)?;
        let exception = failure_exception(event, kind == LifecycleEvent::Failure);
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
                turn_off_message_logging: self.privacy.current().turn_off_message_logging,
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
        kind: LifecycleEvent,
        result: Option<&Json>,
    ) -> Result<Option<OtelModelValue>, LoggerError> {
        let Some(stored) = &payload.response else {
            return Ok(None);
        };
        if kind == LifecycleEvent::Success
            && self.reads_call_details()
            && matches!(payload.call_type.as_str(), "embedding" | "aembedding")
            && *stored == text_object()
        {
            return self.encoded(&embedding_metadata(payload, result)).map(Some);
        }
        self.encoded(stored).map(Some)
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

    fn log_success_event(&self, event: &LoggerEvent) -> Result<(), LoggerError> {
        self.run(event, LifecycleEvent::Success, None)
    }

    fn log_failure_event(&self, event: &LoggerEvent) -> Result<(), LoggerError> {
        self.run(event, LifecycleEvent::Failure, None)
    }

    fn reads_call_details(&self) -> bool {
        matches!(
            self.callback_name.as_str(),
            "arize" | "arize_phoenix" | "weave_otel"
        )
    }

    async fn async_log_success_call(
        &self,
        event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        self.run(&event, LifecycleEvent::Success, Some(&call.response))
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.run(&event, LifecycleEvent::Success, None)
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.run(&event, LifecycleEvent::Failure, None)
    }
}

// Async hooks redact the typed result separately. Sync delivery has only the payload and its totals.
fn embedding_metadata(payload: &StandardLoggingPayload, result: Option<&Json>) -> Json {
    let model = result
        .and_then(response_model_name)
        .unwrap_or(&payload.model);
    let usage = if let Some(Json::Object(fields)) =
        result.and_then(|response| object_field(response, "usage"))
        && !fields.is_empty()
    {
        fields.clone()
    } else {
        let mut totals = object_or_empty(payload.metadata.usage_object.as_ref());
        for (name, count) in [
            ("prompt_tokens", payload.prompt_tokens),
            ("completion_tokens", payload.completion_tokens),
            ("total_tokens", payload.total_tokens),
        ] {
            totals
                .entry(name.to_owned())
                .or_insert_with(|| Json::Number(Number::from(count)));
        }
        totals
    };
    Json::Object(IndexMap::from([
        ("model".to_owned(), Json::Text(model.to_owned())),
        ("object".to_owned(), Json::Text("list".to_owned())),
        ("usage".to_owned(), Json::Object(usage)),
        ("data".to_owned(), Json::List(Vec::new())),
    ]))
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
