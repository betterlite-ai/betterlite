use std::convert::Infallible;

use betterlite_http::error::HttpError;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use futures_util::stream;
use futures_util::stream::BoxStream;

use crate::operation::{ChatCompletion, OperationError, OperationResult, success};
use crate::prepared::Upstream;
use crate::self_hosted_dispatch::{SelfHosted, SelfHostedResult};
use crate::stream_frames;

use super::ChatCall;

mod replies;
pub(super) mod requests;

// Every transform of these members is async, so the send and the reply transform run where execute reaches them, and decode reads the OpenAI wire they produced.
pub(super) fn decode(
    call: &ChatCall,
    upstream: Upstream,
) -> Result<OperationResult, OperationError> {
    match upstream {
        Upstream::Buffered(response) => {
            let chat = parse_chat(response, call.client_model.as_deref())?;
            if call.stream && call.member == SelfHosted::Petals {
                return Ok(OperationResult::SelfHosted(SelfHostedResult::Stream(
                    petal_frames(call, &chat),
                )));
            }
            Ok(OperationResult::Chat(ChatCompletion::OpenAi(Box::new(
                chat,
            ))))
        }
        Upstream::Streaming(response) => {
            let chunks = super::streams::chunks(call.member, response.body_stream());
            let frames =
                stream_frames::frames(chunks, call.member.slug(), &call.request, &call.model);
            Ok(OperationResult::SelfHosted(SelfHostedResult::Stream(
                frames,
            )))
        }
        Upstream::Anthropic(_) => Err(super::failure(String::from(
            "the native chat request was answered as an Anthropic upstream",
        ))),
    }
}

// The petals fake stream reads the one reply LiteLLM slices into 30-character chunks, then a final empty chunk says the stream is done.
fn petal_frames(
    call: &ChatCall,
    chat: &ChatResponse,
) -> BoxStream<'static, Result<Vec<u8>, HttpError>> {
    let chunks: Vec<Result<ProviderChunk, Infallible>> =
        replies::petal_chunks(chat).into_iter().map(Ok).collect();
    stream_frames::frames(
        stream::iter(chunks),
        call.member.slug(),
        &call.request,
        &call.model,
    )
}

fn parse_chat(
    response: UpstreamResponse,
    client_model: Option<&str>,
) -> Result<ChatResponse, OperationError> {
    let checked = success(response)?;
    let chat: ChatResponse =
        serde_json::from_slice(&checked.body).map_err(|source| OperationError::Decode {
            operation: "chat",
            source,
        })?;
    Ok(chat.for_client(client_model))
}
