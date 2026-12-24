use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use secrecy::SecretString;

use crate::call_setup::RequestMap;
use crate::call_wrapper::error::plain_error;
use crate::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use crate::router_completion::ports::ErrorStamps;
use crate::router_completion::types::{Deployment, RouterError};

// B10154's argument failure, for a request key the declared type cannot read.
pub(super) fn argument_error(key: &str, expected: &'static str) -> GenericError {
    GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Argument {
            key: key.to_owned(),
            expected,
        },
        failed_deployment_id: None,
        retry_skip_deployment_id: None,
        response_headers: None,
    }))
}

// docs/compatibility.md: absent or null takes the default, a wrong type is an error naming the field.
pub(super) trait Argument: Sized {
    const EXPECTED: &'static str;

    fn read(value: Option<Json>) -> Option<Self>;
}

pub(super) fn take_argument<T>(
    request: &mut RequestMap,
    key: &'static str,
) -> Result<T, GenericError>
where
    T: Argument,
{
    let Some(value) = T::read(request.shift_remove(key)) else {
        return Err(argument_error(key, T::EXPECTED));
    };
    Ok(value)
}

pub(super) fn text_argument(map: &RequestMap, key: &'static str) -> Result<String, GenericError> {
    let Some(text) = String::read(map.get(key).cloned()) else {
        return Err(argument_error(key, String::EXPECTED));
    };
    Ok(text)
}

// LiteLLM's flag is a bool: only true resolves the request's model as a deployment, the name selection looks up.
pub(super) const fn specific_deployment_name(specific: Option<bool>, model: &str) -> Option<&str> {
    match specific {
        Some(true) => Some(model),
        Some(false) | None => None,
    }
}

impl Argument for String {
    const EXPECTED: &'static str = "a string";

    fn read(value: Option<Json>) -> Option<Self> {
        let Some(Json::Text(text)) = value else {
            return None;
        };
        Some(text)
    }
}

impl Argument for Option<String> {
    const EXPECTED: &'static str = "a string";

    fn read(value: Option<Json>) -> Option<Self> {
        match value {
            None | Some(Json::Null) => Some(None),
            Some(Json::Text(text)) => Some(Some(text)),
            Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => None,
        }
    }
}

impl Argument for Vec<Json> {
    const EXPECTED: &'static str = "a list";

    fn read(value: Option<Json>) -> Option<Self> {
        let Some(Json::List(items)) = value else {
            return None;
        };
        Some(items)
    }
}

impl Argument for Option<Vec<Json>> {
    const EXPECTED: &'static str = "a list";

    fn read(value: Option<Json>) -> Option<Self> {
        match value {
            None | Some(Json::Null) => Some(None),
            Some(Json::List(items)) => Some(Some(items)),
            Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => None,
        }
    }
}

impl Argument for Option<Vec<String>> {
    const EXPECTED: &'static str = "a list of strings";

    fn read(value: Option<Json>) -> Option<Self> {
        let items = match value {
            None | Some(Json::Null) => return Some(None),
            Some(Json::List(items)) => items,
            Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => return None,
        };
        let mut texts = Vec::with_capacity(items.len());
        for item in items {
            let Json::Text(text) = item else {
                return None;
            };
            texts.push(text);
        }
        Some(Some(texts))
    }
}

impl Argument for Option<i64> {
    const EXPECTED: &'static str = "an integer";

    fn read(value: Option<Json>) -> Option<Self> {
        match value {
            None | Some(Json::Null) => Some(None),
            Some(Json::Number(number)) => number.as_i64().map(Some),
            Some(Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => None,
        }
    }
}

impl Argument for Option<f64> {
    const EXPECTED: &'static str = "a number";

    fn read(value: Option<Json>) -> Option<Self> {
        match value {
            None | Some(Json::Null) => Some(None),
            Some(Json::Number(number)) => number.as_f64().map(Some),
            Some(Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => None,
        }
    }
}

impl Argument for bool {
    const EXPECTED: &'static str = "a boolean";

    fn read(value: Option<Json>) -> Option<Self> {
        match value {
            None | Some(Json::Null) => Some(false),
            Some(Json::Bool(flag)) => Some(flag),
            Some(Json::Text(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => None,
        }
    }
}

impl Argument for Option<bool> {
    const EXPECTED: &'static str = "a boolean";

    fn read(value: Option<Json>) -> Option<Self> {
        match value {
            None | Some(Json::Null) => Some(None),
            Some(Json::Bool(flag)) => Some(Some(flag)),
            Some(Json::Text(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => None,
        }
    }
}

impl Argument for Option<Json> {
    const EXPECTED: &'static str = "a value";

    fn read(value: Option<Json>) -> Option<Self> {
        match value {
            None | Some(Json::Null) => Some(None),
            Some(json) => Some(Some(json)),
        }
    }
}

impl Argument for Option<SecretString> {
    const EXPECTED: &'static str = "a string";

    fn read(value: Option<Json>) -> Option<Self> {
        match value {
            None | Some(Json::Null) => Some(None),
            Some(Json::Text(text)) => Some(Some(SecretString::from(text))),
            Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => None,
        }
    }
}

// B017's stamp, seeded with the failure's own id so a re-raise never overwrites the first deployment that failed.
pub(super) fn stamp_failure(
    failure: &mut GenericFailure,
    deployment: &Deployment,
    request: &RequestMap,
    stamps: &dyn ErrorStamps,
) {
    let mut seeded = RouterError::from(class_of(&failure.cause));
    seeded
        .failed_deployment_id
        .clone_from(&failure.failed_deployment_id);
    stamps.stamp(&mut seeded, deployment, request);
    failure.failed_deployment_id = seeded.failed_deployment_id.take();
}

fn class_of(cause: &FailureCause) -> ErrorClass {
    match cause {
        FailureCause::Class(class)
        | FailureCause::Messages { class, .. }
        | FailureCause::Hop { class, .. } => class.clone(),
        FailureCause::Passthrough(error) => plain_error(&error.to_string()),
        FailureCause::Argument { key, expected } => {
            plain_error(&format!("the {key} argument is not {expected}"))
        }
    }
}
