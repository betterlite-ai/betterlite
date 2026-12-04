use std::collections::BTreeMap;

use betterlite_openai::chat::response::{
    AssistantMessage, ChatChoice, ChatResponse, ChatUsage, MessageProviderFields,
};
use betterlite_openai::chat::{FunctionCall, ToolCall as OpenAiToolCall};
use betterlite_openai::compatible_wire::{NEW_ID, system_clock};
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::builtin::Message as BuiltinMessage;
use betterlite_prompts::message_content::{Content, ContentPart, Message};
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use betterlite_streaming::stream_chunk_shaping::records::GenericChunk;
use indexmap::IndexMap;
use serde::Serialize;

use crate::ollama_chat::reply::{ChatChoice as OllamaChoice, OllamaChatResponse, ToolCall};
use crate::operation::OperationError;
use crate::petals::reply::{PetalsChoice, PetalsResponse};

const ASSISTANT_ROLE: &str = "assistant";
const CHAT_OBJECT: &str = "chat.completion";
const PETALS_SLICE: usize = 30;
const STOP_FINISH_REASON: &str = "stop";

// The reply of either Ollama member or of petals, read as LiteLLM's ModelResponse.
pub(super) enum ChatReply {
    Ollama(OllamaChatResponse),
    Petals(PetalsResponse),
}

// LiteLLM's ModelResponse over the shared Ollama reply shape; the reply's reasoning_content has no field here (docs/deviations/B10234.yaml).
pub(super) fn chat_response(reply: ChatReply, client_model: Option<&str>) -> ChatResponse {
    let (model, created, counts, choices) = match reply {
        ChatReply::Ollama(ollama) => {
            let counts = [
                ollama.usage.prompt_tokens,
                ollama.usage.completion_tokens,
                ollama.usage.total_tokens,
            ];
            let choices = ollama
                .choices
                .into_iter()
                .map(Choice::Ollama)
                .map(rendered)
                .collect();
            (ollama.model, ollama.created, counts, choices)
        }
        ChatReply::Petals(petals) => {
            let counts = [
                petals.usage.prompt_tokens,
                petals.usage.completion_tokens,
                petals.usage.total_tokens,
            ]
            .map(|count| u64::try_from(count).unwrap_or(0));
            let choices = petals
                .choices
                .into_iter()
                .map(Choice::Petals)
                .map(rendered)
                .collect();
            (petals.model, petals.created, counts, choices)
        }
    };
    response(model, created, choices, counts, client_model)
}

enum Choice {
    Ollama(OllamaChoice),
    Petals(PetalsChoice),
}

fn rendered(choice: Choice) -> ChatChoice {
    let (index, role, content, tool_calls, finish_reason) = match choice {
        Choice::Ollama(ollama) => (
            ollama.index,
            ollama.message.role,
            ollama.message.content,
            ollama.message.tool_calls.map(openai_tool_calls),
            ollama.finish_reason,
        ),
        Choice::Petals(petals) => (
            u32::try_from(petals.index).unwrap_or(u32::MAX),
            String::from(ASSISTANT_ROLE),
            Some(petals.content),
            None,
            petals.finish_reason,
        ),
    };
    ChatChoice {
        index,
        message: AssistantMessage {
            role,
            content,
            tool_calls,
            annotations: None,
            audio: None,
            refusal: None,
            provider_specific_fields: MessageProviderFields::default(),
        },
        finish_reason: Some(finish_reason),
        logprobs: None,
        provider_specific_fields: BTreeMap::new(),
    }
}

// Triton's transform_response sets only the reply text, so the id, time, model and zero usage come from the response defaults.
pub(super) fn triton_response(
    model: &str,
    text: Option<String>,
    client_model: Option<&str>,
) -> ChatResponse {
    let choices = vec![ChatChoice {
        index: 0,
        message: AssistantMessage {
            role: String::from(ASSISTANT_ROLE),
            content: text,
            tool_calls: None,
            annotations: None,
            audio: None,
            refusal: None,
            provider_specific_fields: MessageProviderFields::default(),
        },
        finish_reason: None,
        logprobs: None,
        provider_specific_fields: BTreeMap::new(),
    }];
    response(
        model.to_owned(),
        system_clock(),
        choices,
        [0; 3],
        client_model,
    )
}

fn response(
    model: String,
    created: i64,
    choices: Vec<ChatChoice>,
    counts: [u64; 3],
    client_model: Option<&str>,
) -> ChatResponse {
    let chat = ChatResponse {
        id: format!("chatcmpl-{}", NEW_ID()),
        object: String::from(CHAT_OBJECT),
        created: u64::try_from(created).unwrap_or(0),
        model,
        choices,
        usage: ChatUsage {
            prompt_tokens: counts[0],
            completion_tokens: counts[1],
            total_tokens: counts[2],
            prompt_tokens_details: None,
            completion_tokens_details: None,
            passthrough: BTreeMap::new(),
        },
        system_fingerprint: None,
        service_tier: None,
        extra: IndexMap::new(),
    };
    chat.for_client(client_model)
}

fn openai_tool_calls(calls: Vec<ToolCall>) -> Vec<OpenAiToolCall> {
    calls
        .into_iter()
        .map(|call| OpenAiToolCall {
            id: call.id,
            kind: call.kind,
            function: FunctionCall {
                name: call.function.name,
                arguments: call.function.arguments,
            },
            passthrough: IndexMap::new(),
        })
        .collect()
}

// LiteLLM's petals branch reads the whole reply as a text and hands CustomStreamWrapper 30 characters at a time.
pub(super) fn petal_chunks(chat: &ChatResponse) -> Vec<ProviderChunk> {
    let text = chat
        .choices
        .first()
        .and_then(|choice| choice.message.content.as_deref())
        .unwrap_or("");
    let characters: Vec<char> = text.chars().collect();
    let mut chunks = Vec::new();
    let mut start = 0_usize;
    while start < characters.len() {
        let end = start.saturating_add(PETALS_SLICE).min(characters.len());
        let slice: String = characters
            .get(start..end)
            .unwrap_or_default()
            .iter()
            .collect();
        chunks.push(generic(&slice, false, ""));
        start = end;
    }
    chunks.push(generic("", true, STOP_FINISH_REASON));
    chunks
}

fn generic(text: &str, is_finished: bool, finish_reason: &str) -> ProviderChunk {
    ProviderChunk::Generic(Box::new(GenericChunk {
        text: text.to_owned(),
        tool_use: None,
        is_finished,
        finish_reason: finish_reason.to_owned(),
        usage: None,
        index: None,
        provider_specific_fields: None,
    }))
}

// The builtin renderers read the builtin message shape, which has a required content field; the wire message goes through its JSON form.
pub(super) fn builtin_messages(
    messages: &[Message],
) -> Result<Vec<BuiltinMessage>, OperationError> {
    let mut converted = Vec::with_capacity(messages.len());
    for message in messages {
        let content = match &message.content {
            Some(Content::Text(text)) => RendererContent::Text(text),
            Some(Content::Parts(parts)) => RendererContent::Parts(parts),
            None => RendererContent::Null,
        };
        let prepared = RendererMessage {
            role: &message.role,
            content,
            fields: &message.provider_specific_fields,
        };
        let bytes =
            serde_json::to_vec(&prepared).map_err(|source| OperationError::Encode { source })?;
        converted.push(
            serde_json::from_slice::<BuiltinMessage>(&bytes)
                .map_err(|source| OperationError::Encode { source })?,
        );
    }
    Ok(converted)
}

#[derive(Serialize)]
struct RendererMessage<'request> {
    role: &'request str,
    content: RendererContent<'request>,
    #[serde(flatten)]
    fields: &'request Object,
}

#[derive(Serialize)]
#[serde(untagged)]
enum RendererContent<'request> {
    Text(&'request str),
    Parts(&'request [ContentPart]),
    Null,
}

mod tests;
