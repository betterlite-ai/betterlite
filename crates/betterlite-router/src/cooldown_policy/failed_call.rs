use betterlite_error::error::{ErrorClass, class_message};
use betterlite_error::normalize::class::Class;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::spend_metadata::merged_spend_metadata;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::call_wrapper::error::class_status;
use chrono::{DateTime, FixedOffset};

use crate::cooldown_decisions::failure::{
    ErrorStatus, FailureClass, FailureFacts, Seconds, TimeoutFacts,
};
use crate::llm_classifier::call::INTERNAL_CALL_ORIGIN_KEY;
use crate::retry_policy::retry_after::parse_retry_after;
use crate::router_observations::logged::{model_info_id, text_field};

// BACKGROUND_RESPONSE_COST_POLL_CALL_ORIGIN, the internal_call_origin the background cost poll stamps on its calls
const BACKGROUND_COST_POLL: &str = "background_response_cost_poll";
// _is_cooldown_required's ignored_strings: a LiteLLM connection error never cools the deployment it wraps
const CONNECTION_ERROR_TEXT: &str = "APIConnectionError";

// the owned values one CooldownAttempt borrows
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedCall {
    pub deployment_id: String,
    pub failure: FailureFacts,
    pub exception: String,
    pub header_retry_after: Option<Seconds>,
    pub requested_model_group: Option<String>,
}

// the call's start and end, which is_caller_timeout_408 measures against the caller's own timeout
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallWindow {
    pub started: Option<DateTime<FixedOffset>>,
    pub ended: Option<DateTime<FixedOffset>>,
}

impl FailedCall {
    #[must_use]
    pub fn from_attempt(
        params: &JsonObject,
        error: &ErrorClass,
        started: DateTime<FixedOffset>,
        ended: DateTime<FixedOffset>,
    ) -> Option<Self> {
        let deployment_id = model_info_id(params)?.to_owned();
        let message = class_message(error);
        let window = CallWindow {
            started: Some(started),
            ended: Some(ended),
        };
        let status = error_status(class_status(error));
        Some(Self {
            deployment_id,
            failure: failure_facts(FailureClass::from(error), status, params, &message, window),
            exception: message,
            header_retry_after: None,
            requested_model_group: requested_model_group(params),
        })
    }

    // Router.deployment_callback_on_failure's reads off model_call_details and the exception
    #[must_use]
    pub fn from_logging(
        state: &LoggingState,
        exception: &ExceptionFacts,
        now_unix_millis: i64,
    ) -> Option<Self> {
        let details = &state.model_call_details;
        let Some(Json::Object(params)) = details.get("litellm_params") else {
            return None;
        };
        let deployment_id = model_info_id(params)?.to_owned();
        let window = CallWindow::from_logging(state, None);
        let message = exception.message.clone().unwrap_or_default();
        let status = error_status(exception.status_code);
        let class = failure_class(exception);
        Some(Self {
            deployment_id,
            failure: failure_facts(class, status, params, &message, window),
            header_retry_after: header_retry_after(exception, now_unix_millis),
            requested_model_group: requested_model_group(params),
            exception: message,
        })
    }
}

impl CallWindow {
    #[must_use]
    pub fn from_logging(state: &LoggingState, ended: Option<DateTime<FixedOffset>>) -> Self {
        let details = &state.model_call_details;
        let moment = |key: &str| {
            let stamp = text_field(details, key)?;
            DateTime::parse_from_rfc3339(stamp).ok()
        };
        Self {
            started: moment("api_call_start_time").or(Some(state.start_time)),
            ended: ended.or_else(|| moment("end_time")),
        }
    }
}

#[must_use]
pub fn wrapped_exception(message: &str) -> Option<FailureClass> {
    message
        .contains(CONNECTION_ERROR_TEXT)
        .then_some(FailureClass::ApiConnection)
}

#[must_use]
pub fn error_status(status: Option<u16>) -> ErrorStatus {
    status.map_or_else(
        || ErrorStatus::Text(String::new()),
        |code| ErrorStatus::Code(i64::from(code)),
    )
}

// the guards deployment_callback_on_failure reads; no betterlite code tags an exception the way mark_advisor_orchestration_failure does
#[must_use]
pub fn failure_facts(
    class: FailureClass,
    status: ErrorStatus,
    params: &JsonObject,
    message: &str,
    window: CallWindow,
) -> FailureFacts {
    FailureFacts {
        class,
        status,
        advisor_orchestration: false,
        background_response_cost_poll: is_background_cost_poll(params),
        wrapped_exception: wrapped_exception(message),
        caller_timeout: Some(caller_timeout(params, window)),
    }
}

// get_litellm_metadata_from_kwargs: litellm_metadata over metadata, as the spend logs merge them
#[must_use]
pub fn requested_model_group(params: &JsonObject) -> Option<String> {
    match merged_spend_metadata(params) {
        Ok(metadata) => text_field(&metadata, "model_group").map(str::to_owned),
        Err(error) => {
            tracing::debug!(%error, "the call's metadata could not be read for its model group");
            None
        }
    }
}

// is_background_response_cost_poll_not_found's origin half: either metadata bucket may carry the marker
#[must_use]
pub fn is_background_cost_poll(params: &JsonObject) -> bool {
    ["metadata", "litellm_metadata"].iter().any(|bucket| {
        let Some(Json::Object(fields)) = params.get(*bucket) else {
            return false;
        };
        text_field(fields, INTERNAL_CALL_ORIGIN_KEY) == Some(BACKGROUND_COST_POLL)
    })
}

// is_caller_timeout_408's reads: litellm_params' client_side_timeout and timeout, and the seconds the call ran
#[must_use]
pub fn caller_timeout(params: &JsonObject, window: CallWindow) -> TimeoutFacts {
    let timeout_seconds = match params.get("timeout") {
        Some(Json::Number(limit)) => limit.as_f64().map(Seconds),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    };
    TimeoutFacts {
        client_side_timeout: params.get("client_side_timeout") == Some(&Json::Bool(true)),
        timeout_seconds,
        elapsed_seconds: window
            .started
            .zip(window.ended)
            .map(|(started, ended)| Seconds(ended.signed_duration_since(started).as_seconds_f64())),
    }
}

// _get_response_headers takes headers, then the response's, then litellm_response_headers; a missing or unparsable retry-after reads -1
fn header_retry_after(exception: &ExceptionFacts, now_unix_millis: i64) -> Option<Seconds> {
    // Python's `not headers` passes over an empty map as well as a missing one
    let headers = [
        &exception.headers,
        &exception.response_headers,
        &exception.litellm_response_headers,
    ]
    .into_iter()
    .flatten()
    .find(|source| !source.is_empty())?;
    let value = headers
        .iter()
        .find(|(name, _value)| name.eq_ignore_ascii_case("retry-after"))
        .map(|(_name, text)| text.as_str());
    Some(retry_after_delay(value, now_unix_millis))
}

#[must_use]
pub fn retry_after_delay(value: Option<&str>, now_unix_millis: i64) -> Seconds {
    let seconds = value
        .and_then(|text| parse_retry_after(text.as_bytes()).ok())
        .map_or(-1, |after| after.seconds_until(now_unix_millis));
    // every negative value falls through to the router default, so -1 stands for all of them
    let whole = i32::try_from(seconds.max(-1)).unwrap_or(i32::MAX);
    Seconds(f64::from(whole))
}

// the typed class when the exception has one, else its class name, read by litellm/exceptions.py's hierarchy
fn failure_class(exception: &ExceptionFacts) -> FailureClass {
    exception.class.map_or_else(
        || named_family(&exception.class_name),
        |class| class_family(class, &exception.class_name),
    )
}

// each LiteLLM class keeps its own family, and CooldownPolicy folds the subclasses into their policy entry
fn class_family(class: Class, class_name: &str) -> FailureClass {
    match class {
        Class::BudgetExceededError => FailureClass::BudgetExceeded,
        Class::RateLimitError => FailureClass::RateLimit,
        Class::AuthenticationError => FailureClass::Authentication,
        Class::PermissionDeniedError => FailureClass::PermissionDenied,
        Class::ContextWindowExceededError => FailureClass::ContextWindowExceeded,
        Class::ContentPolicyViolationError => FailureClass::ContentPolicyViolation,
        Class::GuardrailRaisedException => FailureClass::GuardrailRaised,
        Class::UnsupportedParamsError => FailureClass::UnsupportedParams,
        Class::NotFoundError => FailureClass::NotFound,
        Class::Timeout => FailureClass::Timeout,
        Class::MidStreamFallbackError => FailureClass::MidStreamFallback,
        Class::APIConnectionError => FailureClass::ApiConnection,
        Class::ServiceUnavailableError => FailureClass::ServiceUnavailable,
        Class::InternalServerError => FailureClass::InternalServer,
        Class::BadGatewayError => FailureClass::BadGateway,
        Class::BadRequestError => FailureClass::BadRequest,
        Class::UnprocessableEntityError => FailureClass::UnprocessableEntity,
        // BlockedPiiEntityError and Python's own errors subclass Exception, outside every LiteLLM family
        Class::BlockedPiiEntityError
        | Class::NotImplementedError
        | Class::TypeError
        | Class::KeyError
        | Class::AttributeError
        | Class::IndexError
        | Class::RuntimeError
        | Class::AssertionError
        | Class::ZeroDivisionError => FailureClass::Unclassified,
        Class::Other => named_family(class_name),
    }
}

// InvalidRequestError and MockException subclass openai's classes, not LiteLLM's, so no family claims them
const NAMED_FAMILIES: &[(&str, FailureClass)] = &[
    ("AuthenticationError", FailureClass::Authentication),
    ("NotFoundError", FailureClass::NotFound),
    ("BadRequestError", FailureClass::BadRequest),
    ("ImageFetchError", FailureClass::BadRequest),
    ("VectorStoreSearchError", FailureClass::BadRequest),
    ("RejectedRequestError", FailureClass::BadRequest),
    ("LiteLLMUnknownProvider", FailureClass::BadRequest),
    (
        "UnprocessableEntityError",
        FailureClass::UnprocessableEntity,
    ),
    ("Timeout", FailureClass::Timeout),
    ("PermissionDeniedError", FailureClass::PermissionDenied),
    ("RateLimitError", FailureClass::RateLimit),
    (
        "ContextWindowExceededError",
        FailureClass::ContextWindowExceeded,
    ),
    (
        "ContentPolicyViolationError",
        FailureClass::ContentPolicyViolation,
    ),
    ("ServiceUnavailableError", FailureClass::ServiceUnavailable),
    ("BadGatewayError", FailureClass::BadGateway),
    ("InternalServerError", FailureClass::InternalServer),
    ("APIError", FailureClass::Api),
    ("APIConnectionError", FailureClass::ApiConnection),
    (
        "APIResponseValidationError",
        FailureClass::ApiResponseValidation,
    ),
    (
        "JSONSchemaValidationError",
        FailureClass::JsonSchemaValidation,
    ),
    ("UnsupportedParamsError", FailureClass::UnsupportedParams),
    ("BudgetExceededError", FailureClass::BudgetExceeded),
    ("GuardrailRaisedException", FailureClass::GuardrailRaised),
    ("MidStreamFallbackError", FailureClass::MidStreamFallback),
];

fn named_family(class_name: &str) -> FailureClass {
    NAMED_FAMILIES
        .iter()
        .find(|(name, _family)| *name == class_name)
        .map_or(FailureClass::Unclassified, |(_name, family)| *family)
}
