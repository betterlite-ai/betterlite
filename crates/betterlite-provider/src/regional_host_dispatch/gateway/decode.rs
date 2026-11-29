use betterlite_http::proxy::{StreamResponse, UpstreamResponse};
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::compatible_wire;
use betterlite_openai::gigachat_chat::options::STRUCTURED_OUTPUT;
use betterlite_openai::gigachat_chat::reply::{ReplyInput, transform_response};
use betterlite_openai::gigachat_utils::UuidIds;
use betterlite_prompts::arguments::json::Json;

use crate::operation::{ChatCompletion, OperationError, OperationResult};
use crate::prepared::body;
use crate::prepared::{PreparedRequest, Upstream};
use crate::stream_frames::frames;

use super::execute::gigachat_error;
use super::stream as gigachat_stream;
use super::{Call, Regional, RegionalPrepared, RegionalResult, failure};

pub(super) fn decode(
    _regional: Regional,
    prepared: &PreparedRequest,
    upstream: Upstream,
) -> Result<OperationResult, OperationError> {
    let PreparedRequest::Regional(regional_prepared) = prepared else {
        return Err(failure(String::from(
            "the regional adapter was given another prepared request",
        )));
    };
    match upstream {
        Upstream::Buffered(response) => buffered(regional_prepared, response),
        Upstream::Streaming(response) => Ok(streaming(regional_prepared, response)),
        Upstream::Anthropic(_upstream) => Err(failure(String::from(
            "the regional call was given an Anthropic answer",
        ))),
    }
}

fn buffered(
    prepared: &RegionalPrepared,
    response: UpstreamResponse,
) -> Result<OperationResult, OperationError> {
    match &prepared.call {
        Call::Gigachat(call) => {
            let structured_output = matches!(
                call.call.optional_params.get(STRUCTURED_OUTPUT),
                Some(Json::Bool(true))
            );
            let reply = transform_response(
                &UuidIds,
                &ReplyInput {
                    status_code: response.status,
                    body: &response.body,
                    model: &call.call.model,
                    created: u64::try_from(compatible_wire::system_clock()).unwrap_or_default(),
                    structured_output,
                },
            )
            .map_err(gigachat_error)?;
            // the proxy answers with the model the client asked for, not the one the provider stamped
            let completion = reply.for_client(prepared.request.model.as_deref());
            Ok(OperationResult::Chat(ChatCompletion::OpenAi(Box::new(
                completion,
            ))))
        }
        Call::Minimax(chat) => Ok(OperationResult::Chat(ChatCompletion::OpenAi(Box::new(
            body::parse::<ChatResponse>(response, "chat")?.for_client(chat.client_model.as_deref()),
        )))),
    }
}

fn streaming(prepared: &RegionalPrepared, response: StreamResponse) -> OperationResult {
    match &prepared.call {
        Call::Gigachat(call) => OperationResult::Regional(RegionalResult::Stream(frames(
            gigachat_stream::chunks(response),
            "gigachat",
            &prepared.request,
            &call.call.model,
        ))),
        Call::Minimax(_chat) => OperationResult::Stream(Box::new(response)),
    }
}
