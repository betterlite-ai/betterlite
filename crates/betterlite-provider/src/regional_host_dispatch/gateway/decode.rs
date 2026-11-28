use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_http::proxy::{StreamResponse, UpstreamResponse};
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::gigachat_chat::options::STRUCTURED_OUTPUT;
use betterlite_openai::gigachat_chat::reply::{ReplyInput, transform_response};
use betterlite_openai::gigachat_utils::UuidIds;
use betterlite_prompts::arguments::json::Json;

use crate::operation::{ChatCompletion, OperationError, OperationResult};
use crate::prepared::body;
use crate::prepared::{PreparedRequest, Upstream};
use crate::stream_frames::frames;

use super::prepare::gigachat_error;
use super::stream as gigachat_stream;
use super::{Call, Regional, RegionalPrepared, RegionalResult, failure};

pub(super) fn decode(
    _regional: Regional,
    prepared: &PreparedRequest,
    upstream: Upstream,
) -> Result<OperationResult, OperationError> {
    let PreparedRequest::Regional(prepared) = prepared else {
        return Err(failure(String::from(
            "the regional adapter was given another prepared request",
        )));
    };
    match upstream {
        Upstream::Buffered(response) => buffered(prepared, response),
        Upstream::Streaming(response) => streaming(prepared, response),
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
            let ids = UuidIds;
            let reply = transform_response(
                &ids,
                &ReplyInput {
                    status_code: response.status,
                    body: &response.body,
                    model: &call.call.model,
                    created: now_seconds(),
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

fn streaming(
    prepared: &RegionalPrepared,
    response: StreamResponse,
) -> Result<OperationResult, OperationError> {
    match &prepared.call {
        Call::Gigachat(call) => Ok(OperationResult::Regional(RegionalResult::Stream(frames(
            gigachat_stream::chunks(response),
            "gigachat",
            &prepared.request,
            &call.call.model,
        )))),
        Call::Minimax(_chat) => Ok(OperationResult::Stream(Box::new(response))),
    }
}

// LiteLLM's GigaChat transform stamps the reply with time.time() when the provider sent none.
fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}
