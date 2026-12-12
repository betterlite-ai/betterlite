use super::gateway::{Prepared, rejected};
use crate::operation::{OperationError, success};
use crate::prepared::body::{convert, parse};
use betterlite_bedrock::agentcore_stream::{UuidV4, transport::Chunks};
use betterlite_bedrock::converse_response::{
    decode_converse_reply,
    message::convert_message,
    request::ReplyRequest,
    wire::{Choice, ModelResponse},
};
use betterlite_bedrock::converse_usage::{
    transform::usage_from_batch_output, wire::ConverseTokenUsage,
};
use betterlite_bedrock::openai_invoke::stream::{ResponseStream, StreamInput};
use betterlite_bedrock::reasoning_stream::stream::StreamingHandler;
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_logging::logging_pre_post::args::RawBody;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::chat_choices::stream::chunk_parser;
use betterlite_openai::compatible_wire::system_clock;
use betterlite_openai::stream::SseParser;
use futures_util::{StreamExt as _, stream};
use indexmap::IndexMap;
use std::future::ready;
use uuid::Uuid;

pub(super) fn buffered(
    inner: &Prepared,
    reply: UpstreamResponse,
) -> Result<ChatResponse, OperationError> {
    let call = &inner.completion;
    if call.tag != Tag::Converse {
        return parse(reply, "chat");
    }
    let checked = success(reply)?;
    let response = decode_converse_reply(&checked.body).map_err(rejected)?;
    let request = ReplyRequest {
        model: &call.model,
        messages: &convert(&inner.chat.request.messages)?,
        data: RawBody::default(),
        json_mode: None,
        optional: &convert(&call.optional)?,
        tool_name_mappings: &IndexMap::new(),
    };
    let converted = convert_message(&response, &request, &UuidV4).map_err(rejected)?;
    let usage =
        ConverseTokenUsage::decode(response.usage().map_err(rejected)?).map_err(rejected)?;
    let choice = Choice {
        index: 0,
        finish_reason: converted.finish_reason,
        message: converted.message,
    };
    convert(ModelResponse {
        id: format!("chatcmpl-{}", Uuid::new_v4()),
        created: system_clock(),
        model: call.model.clone(),
        object: "chat.completion".to_owned(),
        system_fingerprint: None,
        choices: vec![choice],
        usage: Some(usage_from_batch_output(&usage).map_err(rejected)?),
        service_tier: None,
        trace: None,
    })
}

pub(super) fn frames(chunks: Chunks) -> Chunks {
    let response = ResponseStream::from(StreamInput {
        stream: chunks,
        sync_stream: false,
        json_mode: None,
    });
    let mut handler = response.handler;
    let mut parser = SseParser::default();
    response
        .input
        .stream
        .map(Some)
        .chain(stream::once(ready(None)))
        .map(move |next| {
            let events = match next {
                Some(bytes) => parser
                    .push(&bytes?)
                    .map_err(|_source| HttpError::TooLarge { limit: 0x0010_0000 })?,
                None => parser.finish(),
            };
            encode(&mut handler, events)
        })
        .filter(|result| ready(!matches!(result,Ok(bytes) if bytes.is_empty())))
        .boxed()
}

fn encode(handler: &mut StreamingHandler, events: Vec<Vec<u8>>) -> Result<Vec<u8>, HttpError> {
    let mut bytes = Vec::new();
    for event in events {
        bytes.extend_from_slice(b"data: ");
        if event == b"[DONE]" {
            bytes.extend_from_slice(&event);
        } else {
            let raw = serde_json::from_slice(&event).map_err(|_source| HttpError::Timeout)?;
            let mut chunk = chunk_parser(&raw, Uuid::new_v4, system_clock)
                .map_err(|_source| HttpError::Timeout)?;
            handler.chunk_parser(&mut chunk);
            serde_json::to_writer(&mut bytes, &chunk).map_err(|_source| HttpError::Timeout)?;
        }
        bytes.extend_from_slice(b"\n\n");
    }
    Ok(bytes)
}
