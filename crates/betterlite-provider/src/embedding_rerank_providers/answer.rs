use std::collections::BTreeMap;
use std::io::Error as IoError;

use betterlite_openai::chat::response::{
    AssistantMessage, ChatChoice, ChatResponse, ChatUsage, MessageProviderFields,
};
use betterlite_openai::chat::{FunctionCall, ToolCall};
use betterlite_openai::cohere_chat_v1::reply::{CohereV1Reply, V1ToolCall};
use betterlite_openai::cohere_chat_v2::reply::CohereV2Reply;
use betterlite_openai::cohere_chat_v2::reply::citations::Annotation;
use betterlite_openai::cohere_chat_v2::reply::tool_calls::ReplyToolCall;
use betterlite_openai::cohere_embedding::response::CohereEmbeddingResponse;
use betterlite_openai::cohere_streams::CohereUsage;
use betterlite_openai::embedding::{
    EmbeddingRecord, EmbeddingResponse, EmbeddingUsage, EmbeddingVector,
};
use betterlite_openai::infinity_embedding::InfinityEmbeddingResponse;
use indexmap::IndexMap;

use super::EmbeddingRerankResult;
use super::error::FamilyError;
use crate::operation::{ChatCompletion, OperationError, OperationResult};

// the routes read only the shared chat and embedding results, so every buffered reply is projected here
pub(super) fn project(
    answer: EmbeddingRerankResult,
    client_model: Option<&str>,
) -> Result<OperationResult, OperationError> {
    projected(answer, client_model).map_err(|error| OperationError::Decode {
        operation: "embedding_rerank",
        source: serde_json::Error::io(IoError::other(error)),
    })
}

fn projected(
    answer: EmbeddingRerankResult,
    client_model: Option<&str>,
) -> Result<OperationResult, FamilyError> {
    match answer {
        EmbeddingRerankResult::CohereV1Chat(reply) => Ok(OperationResult::Chat(
            ChatCompletion::OpenAi(Box::new(cohere_chat(ChatReply::V1(*reply), client_model)?)),
        )),
        EmbeddingRerankResult::CohereV2Chat(reply) => Ok(OperationResult::Chat(
            ChatCompletion::OpenAi(Box::new(cohere_chat(ChatReply::V2(*reply), client_model)?)),
        )),
        EmbeddingRerankResult::CohereEmbedding(reply) => Ok(OperationResult::Embedding(Box::new(
            named(cohere_embedding(*reply)?, client_model),
        ))),
        EmbeddingRerankResult::VoyageEmbedding(reply) => {
            let response = serde_json::from_value(serde_json::to_value(*reply)?)?;
            Ok(OperationResult::Embedding(Box::new(named(
                response,
                client_model,
            ))))
        }
        EmbeddingRerankResult::JinaEmbedding(reply) => Ok(OperationResult::Embedding(Box::new(
            named(*reply, client_model),
        ))),
        EmbeddingRerankResult::InfinityEmbedding(reply) => Ok(OperationResult::Embedding(
            Box::new(named(infinity(*reply), client_model)),
        )),
        EmbeddingRerankResult::Rerank(reply) => Ok(OperationResult::EmbeddingRerank(
            EmbeddingRerankResult::Rerank(reply),
        )),
    }
}

// _override_openai_response_model names the answer after the model the client asked for
fn named(mut response: EmbeddingResponse, client_model: Option<&str>) -> EmbeddingResponse {
    if let Some(model) = client_model {
        model.clone_into(&mut response.model);
    }
    response
}

// the two replies answer one envelope, and only their message, citations extra and usage source differ
enum ChatReply {
    V1(CohereV1Reply),
    V2(CohereV2Reply),
}

fn cohere_chat(answer: ChatReply, client_model: Option<&str>) -> Result<ChatResponse, FamilyError> {
    let (mut response, citations) = match answer {
        ChatReply::V1(reply) => {
            let tool_calls = reply
                .tool_calls
                .map(|calls| calls.into_iter().map(v1_tool_call).collect());
            // the v1 transform writes no annotations, so it passes None
            let message = assistant_message(reply.content, tool_calls, None)?;
            let response =
                chat_response(reply.id, reply.created, reply.model, message, &reply.usage)?
                    .for_client(client_model);
            (response, reply.citations)
        }
        ChatReply::V2(reply) => {
            let tool_calls = reply
                .message
                .tool_calls
                .map(|calls| {
                    calls
                        .into_iter()
                        .map(v2_tool_call)
                        .collect::<Result<Vec<_>, _>>()
                })
                .transpose()?;
            let message =
                assistant_message(reply.message.content, tool_calls, reply.message.annotations)?;
            let response =
                chat_response(reply.id, reply.created, reply.model, message, &reply.usage)?
                    .for_client(client_model);
            (response, None)
        }
    };
    // the v1 transform setattr's citations whenever the reply carries the key, null included
    if let Some(cited) = citations {
        response
            .extra
            .insert(String::from("citations"), serde_json::to_value(cited)?);
    }
    Ok(response)
}

fn assistant_message(
    content: Option<String>,
    tool_calls: Option<Vec<ToolCall>>,
    annotations: Option<Vec<Annotation>>,
) -> Result<AssistantMessage, FamilyError> {
    Ok(AssistantMessage {
        role: String::from("assistant"),
        content,
        tool_calls,
        annotations: annotations
            .map(|items| items.into_iter().map(serde_json::to_value).collect())
            .transpose()?,
        audio: None,
        refusal: None,
        reasoning_content: None,
        provider_specific_fields: MessageProviderFields::default(),
    })
}

// both transforms build the same OpenAI envelope, and only the message and the extra keys differ
fn chat_response(
    id: String,
    created: u64,
    model: String,
    message: AssistantMessage,
    counts: &CohereUsage,
) -> Result<ChatResponse, FamilyError> {
    Ok(ChatResponse {
        id,
        object: String::from("chat.completion"),
        created,
        model,
        choices: vec![choice(message)],
        usage: usage(counts)?,
        system_fingerprint: None,
        service_tier: None,
        extra: IndexMap::new(),
    })
}

fn v1_tool_call(call: V1ToolCall) -> ToolCall {
    ToolCall {
        id: call.id,
        kind: call.kind,
        function: FunctionCall {
            name: call.function.name,
            arguments: call.function.arguments,
        },
        passthrough: IndexMap::new(),
    }
}

// the v2 transform keeps every key of the reply's call and adds the index it enumerated
fn v2_tool_call(call: ReplyToolCall) -> Result<ToolCall, FamilyError> {
    let mut passthrough = IndexMap::new();
    for (name, value) in call.extra {
        passthrough.insert(name, serde_json::to_value(value)?);
    }
    let index = u64::try_from(call.index).map_err(|_error| FamilyError::IndexOverflow)?;
    passthrough.insert(String::from("index"), serde_json::to_value(index)?);
    Ok(ToolCall {
        id: call.id,
        kind: call.kind,
        function: FunctionCall {
            name: call.function.name,
            arguments: call.function.arguments,
        },
        passthrough,
    })
}

fn choice(message: AssistantMessage) -> ChatChoice {
    ChatChoice {
        index: 0_u32,
        message,
        // neither version's transform_response sets a finish_reason, so Choices' default applies
        finish_reason: Some(String::from("stop")),
        logprobs: None,
        provider_specific_fields: BTreeMap::new(),
    }
}

fn usage(counts: &CohereUsage) -> Result<ChatUsage, FamilyError> {
    Ok(ChatUsage {
        passthrough: BTreeMap::new(),
        prompt_tokens: u64::try_from(counts.prompt_tokens)
            .map_err(|_error| FamilyError::UsageOverflow)?,
        completion_tokens: u64::try_from(counts.completion_tokens)
            .map_err(|_error| FamilyError::UsageOverflow)?,
        total_tokens: u64::try_from(counts.total_tokens)
            .map_err(|_error| FamilyError::UsageOverflow)?,
        prompt_tokens_details: None,
        completion_tokens_details: None,
    })
}

fn cohere_embedding(reply: CohereEmbeddingResponse) -> Result<EmbeddingResponse, FamilyError> {
    let usage = reply.usage;
    let data = reply
        .data
        .into_iter()
        .map(|record| {
            let index = u32::try_from(record.index).map_err(|_error| FamilyError::IndexOverflow)?;
            let embedding: EmbeddingVector =
                serde_json::from_value(serde_json::to_value(record.embedding)?)?;
            Ok(EmbeddingRecord {
                object: record.object,
                embedding,
                index,
            })
        })
        .collect::<Result<Vec<_>, FamilyError>>()?;
    Ok(EmbeddingResponse {
        object: reply.object,
        data,
        model: reply.model,
        usage: EmbeddingUsage {
            prompt_tokens: u32::try_from(usage.prompt_tokens)
                .map_err(|_error| FamilyError::UsageOverflow)?,
            completion_tokens: u32::try_from(usage.completion_tokens)
                .map_err(|_error| FamilyError::UsageOverflow)?,
            completion_tokens_details: None,
            // Cohere splits the prompt into text and image tokens, which OpenAI's details have no field for
            prompt_tokens_details: None,
            total_tokens: u32::try_from(usage.total_tokens)
                .map_err(|_error| FamilyError::UsageOverflow)?,
        },
    })
}

fn infinity(reply: InfinityEmbeddingResponse) -> EmbeddingResponse {
    EmbeddingResponse {
        object: String::from("list"),
        data: reply.data.unwrap_or_default(),
        model: reply.model.unwrap_or_default(),
        usage: EmbeddingUsage {
            prompt_tokens: reply.usage.prompt_tokens,
            completion_tokens: 0_u32,
            completion_tokens_details: None,
            prompt_tokens_details: None,
            total_tokens: reply.usage.total_tokens,
        },
    }
}
