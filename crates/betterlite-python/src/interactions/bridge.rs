mod tests;
use async_trait::async_trait;
use betterlite_core::api::interactions::create::error::operation::{ClassScope, OperationFailure};
use betterlite_core::api::responses_handler::operation::AsyncResponsesOperation;
use betterlite_core::api::responses_handler::streams::{
    AsyncResponsesAnswer, AsyncResponsesEventStream, ResponsesAnswer,
};
use betterlite_core::api::responses_transform::request::ResponsesRequest;
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::details::{
    MidStreamFallbackDetails, MidStreamStatus, ResponseDetails,
};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse as Event;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_redact::structured::REDACTED;
use betterlite_sdk::call_wrapper::error::plain_error;
use pyo3::prelude::*;
use pyo3::types::PyList;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde_json::Number;
use std::collections::BTreeMap;
use tokio::task::JoinError;
use tokio_util::task::TaskTracker;

pub(super) struct Responses(pub(super) TaskTracker);
#[derive(Debug, thiserror::Error)]
pub(super) enum Failure {
    #[error("Responses call failed")]
    Call(#[from] PyErr),
    #[error("invalid Responses data")]
    Json(#[from] serde_json::Error),
    #[error("Responses task failed")]
    Join(#[from] JoinError),
}
impl OperationFailure for Failure {
    fn operation_class(&self, scope: &ClassScope<'_>) -> ErrorClass {
        let Self::Call(error) = self else {
            return plain_error(&self.to_string());
        };
        let message = Python::attach(|py| error.value(py).to_string());
        let Ok(payload) = serde_json::from_str::<FailureBody>(&message) else {
            return plain_error(&self.to_string());
        };
        payload.class(scope)
    }
}
#[derive(Deserialize)]
pub(super) struct FailureBody {
    #[serde(rename = "type")]
    pub(super) kind: String,
    pub(super) message: String,
    pub(super) status_code: Option<u16>,
    pub(super) model: Option<String>,
    pub(super) llm_provider: Option<String>,
}
impl FailureBody {
    pub(super) fn class(self, scope: &ClassScope<'_>) -> ErrorClass {
        let message = scrub_message(self.message, scope.credential);
        let model = self.model.unwrap_or_else(|| scope.model.to_owned());
        let provider_name = self
            .llm_provider
            .unwrap_or_else(|| scope.provider.to_owned());
        let mapped = ["BadRequestError", "MidStreamFallbackError"];
        if mapped.contains(&self.kind.as_str()) {
            let context = ErrorContext {
                message: scope.redactor.redact_string(&message),
                model: Some(model),
                provider: Some(provider_name),
                max_retries: None,
                num_retries: None,
                body_type: None,
                body_param: None,
                body_code: None,
            };
            if self.kind == "BadRequestError" {
                let details = ResponseDetails::with_status(context, self.status_code);
                return ErrorClass::BadRequest(Box::new(details));
            }
            return ErrorClass::MidStreamFallback(Box::new(MidStreamFallbackDetails {
                context,
                original_status: self.status_code.map(MidStreamStatus).unwrap_or_default(),
                generated_content: String::new(),
                is_pre_first_chunk: false,
            }));
        }
        let raw = RawException {
            model,
            custom_llm_provider: provider_name,
            error_str: message.clone(),
            status_code: self.status_code,
            status_code_is_synthesized: false,
            message: Some(message),
            body: None,
            exception_type: self.kind,
        };
        dispatch(&DispatchInput::Raw(Box::new(raw)), scope.redactor)
    }
}
// Remove exact echoes before pattern redaction or dispatch can split an unfamiliar key.
fn scrub_message(message: String, credential: Option<&SecretString>) -> String {
    match credential.map(ExposeSecret::expose_secret) {
        Some(secret) if !secret.is_empty() => message.replace(secret, REDACTED),
        Some(_) | None => message,
    }
}
#[derive(Deserialize)]
struct Answer {
    response: Box<ResponsesApiResponse>,
}
struct Events {
    source: Py<PyAny>,
    tasks: TaskTracker,
}

#[async_trait]
impl AsyncResponsesEventStream for Events {
    type Error = Failure;
    #[cfg_attr(test, mutants::skip)]
    async fn next_event(&mut self) -> Option<Result<Event, Failure>> {
        let source = Python::attach(|py| self.source.clone_ref(py));
        let next = self
            .tasks
            .spawn_blocking(move || {
                Python::attach(|py| {
                    let text: Option<String> =
                        source.call_method0(py, "next_chunk")?.extract(py)?;
                    Ok::<_, Failure>(text.map(|json| serde_json::from_str(&json)).transpose()?)
                })
            })
            .await;
        next.map_err(Failure::from).flatten().transpose()
    }
}
#[async_trait]
impl AsyncResponsesOperation for Responses {
    type Context = ();
    type Error = Failure;
    #[cfg_attr(test, mutants::skip)]
    async fn aresponses(
        &self,
        request: &ResponsesRequest,
        (): (),
    ) -> Result<AsyncResponsesAnswer<Failure>, Failure> {
        let payload = payload_text(request)?;
        let tasks = self.0.clone();
        // Both native methods block on the shared runtime, so enter them on a blocking worker.
        self.0
            .spawn_blocking(move || {
                Python::attach(|py| {
                    let module = py.import("betterlite._native")?;
                    let settings = py
                        .import("betterlite._responses.calls")?
                        .call_method0("session_settings")?;
                    let session = module
                        .getattr("NativeResponsesSession")?
                        .call1((settings,))?;
                    let (kind, value): (String, Py<PyAny>) = session
                        .call_method1("responses", (payload, PyList::empty(py)))?
                        .extract()?;
                    if kind == "stream" {
                        let events: Box<dyn AsyncResponsesEventStream<Error = Failure>> =
                            Box::new(Events {
                                source: value,
                                tasks,
                            });
                        return Ok(ResponsesAnswer::Stream(events));
                    }
                    let text: String = value.extract(py)?;
                    let answer: Answer = serde_json::from_str(&text)?;
                    Ok(ResponsesAnswer::Complete(answer.response))
                })
            })
            .await?
    }
}
fn payload_text(call: &ResponsesRequest) -> Result<String, Failure> {
    let mut fields = call.passthrough.clone();
    fields.insert("model".to_owned(), JsonValue::Text(call.model.clone()));
    for (name, value) in [
        ("input", call.input.clone()),
        ("tools", call.tools.clone()),
        ("metadata", call.metadata.clone()),
        (
            "instructions",
            call.instructions.clone().map(JsonValue::Text),
        ),
        ("user", call.user.clone().map(JsonValue::Text)),
        ("stream", call.stream.map(JsonValue::Bool)),
        ("store", call.store.map(JsonValue::Bool)),
        (
            "temperature",
            call.temperature.clone().map(JsonValue::Number),
        ),
        ("top_p", call.top_p.clone().map(JsonValue::Number)),
        (
            "max_output_tokens",
            call.max_output_tokens
                .map(|count| JsonValue::Number(Number::from(count))),
        ),
        (
            "api_key",
            call.api_key
                .as_ref()
                .map(|key| JsonValue::Text(key.expose_secret().to_owned())),
        ),
    ] {
        if let Some(sent) = value {
            fields.insert(name.to_owned(), sent);
        }
    }
    let request = BTreeMap::from([("request", fields)]);
    Ok(serde_json::to_string(&request)?)
}
