use std::convert::Infallible;

use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use futures_util::stream;
use futures_util::stream::BoxStream;

use crate::operation::{ChatCompletion, ChatOperation, OperationError, OperationResult, success};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::self_hosted_dispatch::gateway;
use crate::self_hosted_dispatch::runtime::SelfHostedRuntime;
use crate::self_hosted_dispatch::{SelfHosted, SelfHostedPrepared, SelfHostedResult};
use crate::stream_frames;

use super::{ChatCall, NativeCall};

mod replies;
mod requests;

// A stream answers OperationResult::SelfHosted(SelfHostedResult::Stream(frames)): LiteLLM wraps these members' chunks in CustomStreamWrapper, and B10230's frames writer runs that loop with the member's slug as the provider.
pub(super) fn prepare(
    member: SelfHosted,
    operation: &ChatOperation,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
    runtime: &SelfHostedRuntime,
    stream: bool,
) -> Result<PreparedRequest, OperationError> {
    let call = gateway::chat::native_call(member, operation, deployment, catalog, runtime, stream)?;
    let text_completion = operation
        .request
        .passthrough
        .contains_key(gateway::TEXT_COMPLETION_ROUTE);
    let prepared = ChatCall {
        member,
        model: call.model,
        client_model: operation.request.model.clone(),
        stream,
        api_base: call.api_base,
        headers: call.headers,
        optional_params: call.optional_params,
        messages: call.messages,
        timeout: call.timeout.unwrap_or(deployment.timeout),
        text_completion,
        request: operation.request.clone(),
    };
    Ok(PreparedRequest::SelfHosted(SelfHostedPrepared::Native(
        NativeCall::Chat(Box::new(prepared)),
    )))
}

// Every transform of these members is async, so the send and the reply transform run here and decode reads the OpenAI wire it produced.
pub(super) async fn execute(
    call: &ChatCall,
    client: &ProxiedClient,
    deployment: &Deployment,
) -> Result<Upstream, OperationError> {
    let runtime = gateway::runtime_for(call.member, deployment)?;
    if call.member == SelfHosted::Ollama {
        return requests::ollama(call, runtime, client).await;
    }
    if call.member == SelfHosted::OllamaChat {
        return requests::ollama_chat(call, runtime, client).await;
    }
    if call.member == SelfHosted::Triton {
        return requests::triton(call, runtime, client).await;
    }
    requests::petals(call, runtime, client).await
}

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
