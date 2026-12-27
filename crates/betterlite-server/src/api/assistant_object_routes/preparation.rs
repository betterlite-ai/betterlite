use betterlite_core::api::request_destination::RequestData;
use betterlite_models::decisions::Json;

use super::failure::{HandledFailure, RouteFailure};
use crate::api::request_intake::{IntakeCaller, IntakeFailure};
use crate::api::request_setup;

// add_litellm_data_to_request as B1103 exposes it for this edge; the legacy handlers hand it no request model
pub(crate) fn prepare(caller: &IntakeCaller, body: &[u8]) -> Result<RequestData, HandledFailure> {
    let Some(server) = caller.server.as_deref() else {
        return Err(HandledFailure::Raised(RouteFailure::plain(String::from(
            "the assistant route is not attached to the server",
        ))));
    };
    match request_setup::prepare(server, caller, body) {
        Ok(outcome) => Ok(outcome.data),
        Err(failure) => Err(http_failure(&failure)),
    }
}

// add_litellm_data_to_request raises HTTPExceptions whose detail is the message text
fn http_failure(failure: &IntakeFailure) -> HandledFailure {
    HandledFailure::Http {
        status: failure.status.as_u16(),
        detail: Json::Text(failure.message.clone()),
    }
}
