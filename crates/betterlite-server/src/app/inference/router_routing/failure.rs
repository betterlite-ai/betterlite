use std::collections::BTreeMap;

use betterlite_error::envelope::WireField;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};

use crate::messages_call::{CallFailure, MessagesCallError};
use crate::sse_data_generator::types::{FailureKind, FailureParam, FailureType, StreamFailure};

// RouterErrorTypes: the two types the router writes on a RouterRateLimitError
const ROUTER_RATE_LIMIT_TYPES: [&str; 2] = ["rate_limit_error", "all_deployments_in_cooldown"];
const COOLDOWN_PREFIX: &str = "Try again in ";
const COOLDOWN_SUFFIX: &str = " seconds.";
const RATE_LIMIT_STATUS: u16 = 429;
const INTERNAL_STATUS: u16 = 500;

// The proxy's view of a LiteLLM exception: its status, text, type, param and response headers.
#[must_use]
pub fn class_failure(class: &ErrorClass) -> CallFailure {
    let metadata = class.metadata();
    CallFailure {
        status: Some(metadata.status_code),
        message: class_message(class),
        error_type: wire_text(metadata.error_type),
        param: wire_text(metadata.param),
        headers: metadata.allowed_response_headers,
        timeout: None,
        cooldown: router_cooldown(class),
    }
}

fn wire_text(field: WireField) -> Option<String> {
    match field {
        WireField::Text(text) => Some(text),
        WireField::Missing(_) | WireField::Null => None,
    }
}

// The router's class carries no seconds field, so the cooldown_time comes back from the text no_deployment.rs writes
fn router_cooldown(class: &ErrorClass) -> Option<f64> {
    let ErrorClass::Api(details) = class else {
        return None;
    };
    let named = details
        .context
        .body_type
        .as_deref()
        .is_some_and(|kind| ROUTER_RATE_LIMIT_TYPES.contains(&kind));
    if details.status != RATE_LIMIT_STATUS || !named {
        return None;
    }
    let (_, rest) = details.context.message.split_once(COOLDOWN_PREFIX)?;
    let (seconds, _) = rest.split_once(COOLDOWN_SUFFIX)?;
    seconds.parse::<f64>().ok()
}

#[must_use]
pub fn internal_failure(message: String) -> MessagesCallError {
    MessagesCallError::Call(Box::new(CallFailure {
        status: Some(INTERNAL_STATUS),
        message,
        error_type: None,
        param: None,
        headers: BTreeMap::new(),
        timeout: None,
        cooldown: None,
    }))
}

// What the router raised, as the messages steps answer it: a class keeps its status, anything else is a 500.
#[must_use]
pub fn generic_failure(error: GenericError) -> MessagesCallError {
    let message = error.to_string();
    let GenericError::Failed(failure) = error else {
        return internal_failure(message);
    };
    match failure.cause {
        FailureCause::Class(class)
        | FailureCause::Messages { class, .. }
        | FailureCause::Hop { class, .. } => {
            MessagesCallError::Call(Box::new(class_failure(&class)))
        }
        FailureCause::Passthrough(_) | FailureCause::Argument { .. } => internal_failure(message),
    }
}

// An event the stream could not produce ends it with its text, as LiteLLM's iterator raises it.
#[must_use]
pub fn stream_failure(message: String) -> StreamFailure {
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
