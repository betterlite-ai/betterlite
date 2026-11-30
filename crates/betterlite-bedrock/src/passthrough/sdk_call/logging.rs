use betterlite_core::api::passthrough_call::aws::{AwsFlavor, AwsReply};
use betterlite_models::decisions::Json;
use betterlite_openai::passthrough::transformation::types::{PassthroughLogging, RelayedReply};

use crate::mantle_settings::passthrough::logging_non_streaming_response;
use crate::passthrough::error::PassthroughFailure;
use crate::passthrough::reply::ReplyPorts;
// BedrockMantlePassthroughConfig forwards a converse endpoint with the Bedrock shape and keeps its own provider otherwise
pub(super) fn flavor_logged_reply(
    ports: &ReplyPorts<'_>,
    reply: AwsReply<'_>,
    logging_obj: &mut dyn PassthroughLogging,
) -> Result<Option<Json>, PassthroughFailure> {
    match reply.flavor {
        AwsFlavor::Bedrock => ports.logged_reply(
            reply.target,
            RelayedReply {
                response: reply.response,
                headers: reply.headers,
            },
            reply.request_data,
            logging_obj,
        ),
        AwsFlavor::Mantle => logging_non_streaming_response(
            *reply.target,
            reply.response,
            reply.request_data,
            |shaped, relayed, data| {
                ports.logged_reply(
                    &shaped,
                    RelayedReply {
                        response: relayed,
                        headers: reply.headers,
                    },
                    data,
                    logging_obj,
                )
            },
        ),
    }
}
