use http::HeaderMap;
use std::str;
use std::sync::Arc;

use betterlite_bedrock::{
    bedrock_http_stream::{
        StreamDeps,
        error::HttpStreamError,
        invoke::{InvokeCall, open_call},
    },
    invoke_events::DecoderClock,
    invoke_stream::{InvokeStreamCall, StreamTransport, stream_transport},
};
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_openai::chat_choices::{
    stream::chunk_parser,
    wire::{ChoiceLogprobs, StreamChoice, StreamDelta, StreamReply},
};
use betterlite_streaming::stream_chunk_shaping::records::Usage;
use serde::{Deserialize, Serialize};

use super::{
    Completion,
    gateway::stream_failure::stream_error,
    gateway::{Carried, malformed, rejected, unavailable},
    reply,
    transform::Inputs,
};
use crate::{
    anthropic_dispatch::gateway::runtime::AnthropicRuntime,
    operation::OperationError,
    prepared::{PreparedChat, Upstream, body::convert},
};

pub(super) const fn uses_invoke(call: &Completion) -> bool {
    call.stream.0
        && !matches!(
            call.tag,
            Tag::Converse
                | Tag::InvokeAgent
                | Tag::AgentCore
                | Tag::OpenAi
                | Tag::RuntimeChatCompletions
                | Tag::Mantle
                | Tag::ClaudePlatform
        )
}

// The native wrapper decides from the resolved endpoint, independently of the standard HTTP handler's options.
pub(super) async fn send(
    inputs: &Inputs<'_>,
    shared: &AnthropicRuntime,
    request: &PreparedChat,
    client: &ProxiedClient,
    state: &mut Carried,
) -> Result<Upstream, OperationError> {
    let http = &request.http;
    let data = serde_json::from_slice(&http.body).map_err(rejected)?;
    let messages = convert(&inputs.chat.request.messages)?;
    let native = InvokeStreamCall {
        model: &inputs.call.model,
        api_base: http.url.as_str(),
        headers: http.headers.clone(),
        data: &data,
        messages: &messages,
        json_mode: state.json_mode,
        signed_json_body: Some(&http.body),
        control: inputs.chat.control,
    };
    let transport = stream_transport(&native, false);
    if !transport.fake_stream {
        return request.send(client, true).await;
    }
    let sources = inputs.runtime.sources;
    let deps = StreamDeps {
        supplied: None,
        default: Arc::new(client.clone()),
        ids: Arc::new(sources),
        clock: sources.clock,
        redactor: &shared.redactor,
        timeout: http.deadline,
        now: (sources.now)(),
    };
    let raw = open(transport, &deps, &http.body).await?;
    state.fake = Some(reply::fake_stream(
        inputs,
        shared,
        &http.body,
        &raw,
        state.json_mode,
    )?);
    Ok(Upstream::Buffered(raw))
}

async fn open(
    transport: StreamTransport<'_>,
    deps: &StreamDeps<'_>,
    signed: &[u8],
) -> Result<UpstreamResponse, OperationError> {
    let call = InvokeCall {
        model: transport.model,
        api_base: transport.api_base,
        headers: transport.headers,
        data: str::from_utf8(signed).map_err(malformed)?,
        signed_json_body: transport.signed_json_body,
        messages: transport.messages,
        fake_stream: transport.fake_stream,
        json_mode: transport.json_mode,
        provider: transport.provider,
        sync: transport.sync,
    };
    let pending = open_call(&call, deps)
        .await
        .map_err(|error| opening_error(error, call.model))?;
    Ok(UpstreamResponse {
        status: pending.head.status,
        headers: pending.head.headers,
        body: pending.body.ok_or_else(unavailable)?,
    })
}

fn opening_error(error: HttpStreamError, model: &str) -> OperationError {
    if let HttpStreamError::Provider {
        status,
        error: service,
    } = error
    {
        let failure = stream_error("bedrock", model, status, &service.error.message);
        return OperationError::Provider {
            response: Box::new(UpstreamResponse {
                status: failure.status,
                headers: HeaderMap::new(),
                body: serde_json::to_vec(&failure.body).unwrap_or_default(),
            }),
        };
    }
    malformed(error)
}

#[derive(Deserialize, Serialize)]
struct Buffered {
    id: String,
    // InvokeAgent only reports a model when an orchestration trace names one.
    model: Option<String>,
    created: i64,
    choices: Vec<Choice>,
    usage: Option<Usage>,
    service_tier: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Choice {
    index: i64,
    #[serde(rename(deserialize = "message"))]
    delta: StreamDelta,
    finish_reason: Option<String>,
    logprobs: Option<ChoiceLogprobs>,
}

// The shared shaper sees the buffered deltas first and the matching finish reasons on their own turn.
pub(super) fn chunks(body: &[u8], clock: DecoderClock) -> Result<[StreamReply; 2], OperationError> {
    let answer: Buffered = serde_json::from_slice(body).map_err(malformed)?;
    let raw = serde_json::to_value(answer).map_err(malformed)?;
    let mut reply = chunk_parser(&raw, clock.next_id, clock.now).map_err(malformed)?;
    let choices = reply
        .choices
        .iter_mut()
        .map(|choice| StreamChoice {
            index: choice.index,
            finish_reason: choice
                .finish_reason
                .take()
                .or_else(|| Some(String::from("stop"))),
            delta: StreamDelta::default(),
            logprobs: None,
        })
        .collect();
    let stop = StreamReply {
        id: reply.id.clone(),
        object: reply.object,
        created: reply.created,
        model: reply.model.clone(),
        choices,
        usage: reply.usage.take(),
        service_tier: reply.service_tier.clone(),
    };
    Ok([reply, stop])
}
