use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::gigachat_chat::options::STRUCTURED_OUTPUT;
use betterlite_openai::gigachat_chat::reply::{ReplyInput, transform_response};
use betterlite_openai::gigachat_utils::UuidIds;
use betterlite_prompts::arguments::json::Json;

use crate::operation::{ChatCompletion, OperationError, OperationResult};
use crate::prepared::body;
use crate::prepared::{PreparedChat, PreparedRequest, Upstream};
use crate::stream_frames::frames;

use super::prepare::gigachat_error;
use super::stream as gigachat_stream;
use super::{Call, GigachatCall, Regional, RegionalPrepared, RegionalResult, failure};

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
    match &prepared.call {
        Call::Gigachat(call) => gigachat(call, prepared, upstream),
        Call::Minimax(chat) => minimax(chat, upstream),
    }
}

fn gigachat(
    call: &GigachatCall,
    prepared: &RegionalPrepared,
    upstream: Upstream,
) -> Result<OperationResult, OperationError> {
    match upstream {
        Upstream::Buffered(response) => {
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
        Upstream::Streaming(response) => {
            let chunks = gigachat_stream::chunks(response);
            Ok(OperationResult::Regional(RegionalResult::Stream(frames(
                chunks,
                "gigachat",
                &prepared.request,
                &call.call.model,
            ))))
        }
        Upstream::Anthropic(_upstream) => Err(failure(String::from(
            "the GigaChat call was given an Anthropic answer",
        ))),
    }
}

fn minimax(chat: &PreparedChat, upstream: Upstream) -> Result<OperationResult, OperationError> {
    match upstream {
        Upstream::Buffered(response) => {
            Ok(OperationResult::Chat(ChatCompletion::OpenAi(Box::new(
                body::parse::<ChatResponse>(response, "chat")?
                    .for_client(chat.client_model.as_deref()),
            ))))
        }
        Upstream::Streaming(response) => Ok(OperationResult::Stream(Box::new(response))),
        Upstream::Anthropic(_upstream) => Err(failure(String::from(
            "the MiniMax call was given an Anthropic answer",
        ))),
    }
}

// LiteLLM's GigaChat transform stamps the reply with time.time() when the provider sent none.
fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}
