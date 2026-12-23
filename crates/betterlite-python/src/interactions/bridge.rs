mod tests;
use super::convert::ErrorPayload;
use async_trait::async_trait;
use betterlite_core::api::interactions::create::error::operation::{ClassScope, OperationFailure};
use betterlite_core::api::responses_handler::operation::AsyncResponsesOperation;
use betterlite_core::api::responses_handler::streams::{
    AsyncResponsesAnswer, AsyncResponsesEventStream, ResponsesAnswer,
};
use betterlite_core::api::responses_transform::request::ResponsesRequest;
use betterlite_error::error::details::{
    ApiDetails, BudgetExceededDetails, GuardrailDetails, MidStreamFallbackDetails, MidStreamStatus,
    RateLimitDetails, ResponseDetails, SchemaValidationDetails, TimeoutDetails, TimeoutStatus,
};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::rate_limit::RateLimitCategory;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse as Event;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_redact::structured::REDACTED;
use betterlite_sdk::call_wrapper::budget::BUDGET_EXCEEDED_STATUS;
use betterlite_sdk::call_wrapper::error::plain_error;
use pyo3::prelude::*;
use pyo3::types::PyList;
use rust_decimal::Decimal;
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
        let text = Python::attach(|py| error.value(py).to_string());
        let Ok(payload) = serde_json::from_str::<ErrorPayload>(&text) else {
            return plain_error(&self.to_string());
        };
        let message = scrub_message(payload.message, scope.credential);
        let context = ErrorContext {
            message: scope.redactor.redact_string(&message),
            model: Some(payload.model.unwrap_or_else(|| scope.model.to_owned())),
            provider: Some(
                payload
                    .llm_provider
                    .unwrap_or_else(|| scope.provider.to_owned()),
            ),
            max_retries: None,
            num_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        };
        mapped(&payload.kind, context, payload.status_code, payload.headers)
    }
}

// Responses already classified the event. Its status alone cannot recover the exception name.
fn mapped(
    kind: &str,
    context: ErrorContext,
    status: Option<u16>,
    headers: BTreeMap<String, String>,
) -> ErrorClass {
    macro_rules! response {
        ($variant:ident) => {
            ErrorClass::$variant(Box::new(ResponseDetails::with_status(context, status)))
        };
    }
    match kind {
        "AuthenticationError" => response!(Authentication),
        "BadRequestError" => response!(BadRequest),
        "NotFoundError" => response!(NotFound),
        "PermissionDeniedError" => response!(PermissionDenied),
        "UnprocessableEntityError" => response!(UnprocessableEntity),
        "ContentPolicyViolationError" => response!(ContentPolicyViolation),
        "ContextWindowExceededError" => response!(ContextWindowExceeded),
        "ServiceUnavailableError" => ErrorClass::ServiceUnavailable(Box::new(context)),
        "InternalServerError" => ErrorClass::InternalServer(Box::new(context)),
        "BadGatewayError" => ErrorClass::BadGateway(Box::new(context)),
        "APIConnectionError" => ErrorClass::ApiConnection(Box::new(context)),
        "APIResponseValidationError" => ErrorClass::ApiResponseValidation(Box::new(context)),
        "UnsupportedParamsError" => ErrorClass::UnsupportedParams(Box::new(context)),
        "APIError" => ErrorClass::Api(Box::new(ApiDetails {
            context,
            status: status.unwrap_or(500),
        })),
        "Timeout" => ErrorClass::Timeout(Box::new(TimeoutDetails {
            context,
            original_status: status.map(TimeoutStatus).unwrap_or_default(),
        })),
        "RateLimitError" => ErrorClass::RateLimit(Box::new(RateLimitDetails {
            context,
            category: RateLimitCategory::VendorRateLimit,
            dimension: None,
            headers,
        })),
        "MidStreamFallbackError" => stream_fallback(context, status),
        "GuardrailRaisedException" => guardrail(context.message, status),
        "BudgetExceededError" => budget_exceeded(context.message, context.provider, status),
        "JSONSchemaValidationError" => schema_validation(context),
        _ => ErrorClass::Unclassified(Box::new(context)),
    }
}

fn stream_fallback(context: ErrorContext, status: Option<u16>) -> ErrorClass {
    ErrorClass::MidStreamFallback(Box::new(MidStreamFallbackDetails {
        context,
        original_status: status.map(MidStreamStatus).unwrap_or_default(),
        generated_content: String::new(),
        is_pre_first_chunk: false,
    }))
}
fn guardrail(message: String, status: Option<u16>) -> ErrorClass {
    ErrorClass::GuardrailRaised(Box::new(GuardrailDetails {
        guardrail_name: None,
        message,
        status_code: status.unwrap_or(400),
        blocked_content: false,
    }))
}
fn budget_exceeded(message: String, provider: Option<String>, status: Option<u16>) -> ErrorClass {
    // The Responses exception payload carries the message but omits the budget and current spend.
    let details = BudgetExceededDetails {
        current_cost: Decimal::ZERO,
        max_budget: Decimal::ZERO,
        message: Some(message),
        provider: provider.unwrap_or_default(),
        entity_type: None,
        entity_id: None,
        status_code: status.unwrap_or(BUDGET_EXCEEDED_STATUS),
    };
    ErrorClass::BudgetExceeded(Box::new(details))
}
fn schema_validation(context: ErrorContext) -> ErrorClass {
    ErrorClass::JsonSchemaValidation(Box::new(SchemaValidationDetails {
        model: context.model.unwrap_or_default(),
        provider: context.provider.unwrap_or_default(),
        raw_response: context.message,
        schema: String::new(),
    }))
}
// Remove exact echoes before pattern redaction or dispatch can split an unfamiliar key.
pub(super) fn scrub_message(message: String, credential: Option<&SecretString>) -> String {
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
