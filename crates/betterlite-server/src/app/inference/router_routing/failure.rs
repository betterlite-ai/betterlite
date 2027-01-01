use betterlite_error::envelope::WireField;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_models::decisions::Json;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_completion::types::RouterError;

use crate::messages_call::{CallFailure, Context, MessagesCallError};
use crate::sse_data_generator::types::{FailureKind, FailureParam, FailureType, StreamFailure};

// RouterErrorTypes: the two types the router writes on a RouterRateLimitError
const ROUTER_RATE_LIMIT_TYPES: [&str; 2] = ["rate_limit_error", "all_deployments_in_cooldown"];
const COOLDOWN_PREFIX: &str = "Try again in ";
const COOLDOWN_SUFFIX: &str = " seconds.";
const RATE_LIMIT_STATUS: u16 = 429;

// The proxy's view of a LiteLLM exception: its status, text, type, param and response headers; a plain error is a 500.
#[must_use]
pub fn class_failure(class: &ErrorClass) -> MessagesCallError {
    let metadata = class.metadata();
    MessagesCallError::Call(Box::new(CallFailure {
        status: Some(metadata.status_code),
        message: class_message(class),
        error_type: wire_text(metadata.error_type),
        param: wire_text(metadata.param),
        headers: metadata.allowed_response_headers,
        timeout: None,
        cooldown: router_cooldown(class),
        provider_headers: None,
    }))
}

pub(crate) fn wire_text(field: WireField) -> Option<String> {
    match field {
        WireField::Text(text) => Some(text),
        WireField::Missing(_) | WireField::Null => None,
    }
}

// The cooldown_time comes back from the text no_deployment.rs writes; a generic call's no-deployment error is a plain class with the router's type
fn router_cooldown(class: &ErrorClass) -> Option<f64> {
    let context = if let ErrorClass::Api(details) = class
        && details.status == RATE_LIMIT_STATUS
    {
        &details.context
    } else if let ErrorClass::Unclassified(plain) = class {
        plain.as_ref()
    } else {
        return None;
    };
    let named = context
        .body_type
        .as_deref()
        .is_some_and(|kind| ROUTER_RATE_LIMIT_TYPES.contains(&kind));
    if !named {
        return None;
    }
    let (_, rest) = context.message.split_once(COOLDOWN_PREFIX)?;
    let (seconds, _) = rest.split_once(COOLDOWN_SUFFIX)?;
    seconds.parse::<f64>().ok()
}

// What the router raised, as the messages steps answer it: a class keeps its status, anything else is a 500, and the provider's headers ride along.
#[must_use]
pub fn generic_failure(error: GenericError) -> MessagesCallError {
    // LiteLLM's router re-raises AnthropicContextManagementError as it is, so the route answers it on its own branch with no headers
    if let GenericError::Failed(failure) = &error
        && let FailureCause::Context { error: raised, .. } = &failure.cause
    {
        return MessagesCallError::Context(Context {
            status: raised.status_code,
            message: raised.message.clone(),
        });
    }
    let mut answer = class_failure(&error.class());
    if let (MessagesCallError::Call(call), GenericError::Failed(failure)) = (&mut answer, error) {
        call.provider_headers = failure.response_headers;
    }
    answer
}

// What Router.acompletion raised: the class's fields, the no-deployment type and cooldown_time, and the provider's headers; a polyfill error keeps its own branch
#[must_use]
pub fn router_failure(error: RouterError) -> MessagesCallError {
    if let Some(raised) = error.context {
        return MessagesCallError::Context(Context {
            status: raised.status_code,
            message: raised.message,
        });
    }
    let mut answer = class_failure(&error.class);
    if let MessagesCallError::Call(call) = &mut answer {
        if let Some(facts) = error.no_deployment {
            call.cooldown = Some(facts.cooldown_time);
            call.error_type = Some(facts.error_type);
        }
        if let Some(Json::Number(seconds)) = error.timeout.as_deref() {
            call.timeout = seconds.as_f64();
        }
        call.provider_headers = error.response_headers;
    }
    answer
}

pub(crate) fn audio_failure(error: GenericError) -> MessagesCallError {
    let metadata = error.class().metadata();
    let mut answer = generic_failure(error);
    let MessagesCallError::Call(call) = &mut answer else {
        return answer;
    };
    let kind = call.error_type.as_deref().unwrap_or_default();
    let cooled = ROUTER_RATE_LIMIT_TYPES.contains(&kind);
    if cooled || metadata.param == WireField::MISSING {
        call.param = Some("None".to_owned());
    }
    if metadata.error_type == WireField::MISSING {
        call.error_type = Some("None".to_owned());
    }
    answer
}

// A class raised in the middle of a stream ends it with the status, type and param its exception carries.
#[must_use]
pub fn class_stream_failure(class: &ErrorClass) -> StreamFailure {
    let details = class.metadata();
    StreamFailure {
        status_code: Some(details.status_code),
        error_type: match details.error_type {
            WireField::Missing(_) => FailureType::Missing,
            WireField::Null => FailureType::Null,
            WireField::Text(text) => FailureType::Text(text),
        },
        param: match details.param {
            WireField::Missing(_) => FailureParam::Missing,
            WireField::Null => FailureParam::Null,
            WireField::Text(text) => FailureParam::Text(text),
        },
        ..stream_failure(class_message(class))
    }
}

// An event the stream could not produce ends it with its text, as LiteLLM's iterator raises it.
#[must_use]
pub const fn stream_failure(message: String) -> StreamFailure {
    StreamFailure {
        message,
        error_type: FailureType::Missing,
        param: FailureParam::Missing,
        status_code: None,
        code: None,
        body: None,
        kind: FailureKind::Other,
    }
}
