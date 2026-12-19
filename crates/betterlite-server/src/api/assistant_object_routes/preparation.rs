use betterlite_core::api::request_destination::RequestData;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;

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
    let original = empty_chat_request()?;
    match request_setup::prepare(server, caller, &original, body) {
        Ok(outcome) => Ok(outcome.result.data),
        Err(failure) => Err(http_failure(&failure)),
    }
}

// the tail replays into a chat request the three handlers never read
fn empty_chat_request() -> Result<ChatRequest, HandledFailure> {
    serde_json::from_str("{\"messages\":[]}")
        .map_err(|error| HandledFailure::Raised(RouteFailure::plain(error.to_string())))
}

// add_litellm_data_to_request raises HTTPExceptions whose detail is the message text
fn http_failure(failure: &IntakeFailure) -> HandledFailure {
    HandledFailure::Http {
        status: failure.status.as_u16(),
        detail: Json::Text(failure.message.clone()),
    }
}
