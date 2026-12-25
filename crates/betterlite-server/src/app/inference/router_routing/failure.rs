use betterlite_error::envelope::WireField;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError, GenericFailure};

use crate::messages_call::{CallFailure, MessagesCallError};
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

fn wire_text(field: WireField) -> Option<String> {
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
    let message = error.to_string();
    let GenericError::Failed(failure) = error else {
        return class_failure(&plain_error(&message));
    };
    let GenericFailure {
        cause,
        response_headers,
        ..
    } = *failure;
    let class = match cause {
        FailureCause::Class(class)
        | FailureCause::Messages { class, .. }
        | FailureCause::Hop { class, .. } => class,
        // a bare Exception on LiteLLM's side, so the proxy answers it as a 500
        FailureCause::Passthrough(_) | FailureCause::Argument { .. } => plain_error(&message),
    };
    let mut answer = class_failure(&class);
    if let MessagesCallError::Call(call) = &mut answer {
        call.provider_headers = response_headers;
    }
    answer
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
