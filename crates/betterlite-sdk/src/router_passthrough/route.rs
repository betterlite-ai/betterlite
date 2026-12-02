use betterlite_core::api::passthrough_call::{PassthroughCallError, PassthroughReply};

use super::INTERNAL_STATUS;
use crate::router_call_contract::GenericOutcome;
use crate::router_call_contract::error::{FailureCause, GenericError};

// The generic engine answers with one of four bodies; a passthrough call only has the http one
pub(super) fn passthrough_answer(
    answer: Result<GenericOutcome, GenericError>,
) -> Result<PassthroughReply, PassthroughCallError> {
    match answer {
        Ok(GenericOutcome::Http(reply)) => Ok(reply),
        Ok(GenericOutcome::Json(_) | GenericOutcome::Bytes(_) | GenericOutcome::Stream(_)) => {
            Err(PassthroughCallError::Routing {
                status: INTERNAL_STATUS,
                message: String::from(
                    "the allm_passthrough_route call answered with a body that is not an http reply",
                ),
            })
        }
        Err(error) => Err(routing_error(error)),
    }
}

// The exception the router raised, as the Routing error the proxy relays
fn routing_error(error: GenericError) -> PassthroughCallError {
    let message = error.to_string();
    match error {
        GenericError::UnknownCallType(_) => PassthroughCallError::Routing {
            status: INTERNAL_STATUS,
            message,
        },
        GenericError::Failed(failure) => match failure.cause {
            FailureCause::Passthrough(source) => source,
            FailureCause::Class(class) | FailureCause::Messages { class, .. } => {
                PassthroughCallError::Routing {
                    status: class.metadata().status_code,
                    message,
                }
            }
            FailureCause::Argument { .. } => PassthroughCallError::Routing {
                status: INTERNAL_STATUS,
                message,
            },
        },
    }
}
