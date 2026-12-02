use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;

use super::{PASSTHROUGH_ON_NO_DEPLOYMENT, SPECIFIC_DEPLOYMENT};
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
    }))
}

// A required key read as text, or the failure naming it.
pub(super) fn text_argument(map: &RequestMap, key: &'static str) -> Result<String, GenericError> {
    match map.get(key) {
        Some(Json::Text(text)) => Ok(text.clone()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(argument_error(key, "a string"))
        }
    }
}

// passthrough_on_no_deployment leaves the request before selection: absent or null is false.
pub(super) fn passthrough_flag(request: &mut RequestMap) -> Result<bool, GenericError> {
    match request.shift_remove(PASSTHROUGH_ON_NO_DEPLOYMENT) {
        None | Some(Json::Null) => Ok(false),
        Some(Json::Bool(flag)) => Ok(flag),
        Some(Json::Text(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(argument_error(PASSTHROUGH_ON_NO_DEPLOYMENT, "a boolean"))
        }
    }
}

// specific_deployment leaves the request before selection: absent or null pins nothing.
pub(super) fn take_specific(request: &mut RequestMap) -> Result<Option<String>, GenericError> {
    match request.shift_remove(SPECIFIC_DEPLOYMENT) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(model)) => Ok(Some(model)),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(argument_error(SPECIFIC_DEPLOYMENT, "a string"))
        }
    }
}

// The router error becomes B10154's failure, keeping its class; num_retries and timeout have no place there.
pub(super) fn generic_from_router(error: RouterError) -> GenericError {
    GenericError::from(error.class)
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
        FailureCause::Class(class) => class.clone(),
        FailureCause::Passthrough(error) => plain_error(&error.to_string()),
        FailureCause::Argument { key, expected } => {
            plain_error(&format!("the {key} argument is not {expected}"))
        }
    }
}
