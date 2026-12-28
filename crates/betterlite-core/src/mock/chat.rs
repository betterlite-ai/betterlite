use betterlite_config::sections::mock_response::failure::MockError;
use betterlite_config::sections::mock_response::selection::MockPlan;
use betterlite_config::sections::mock_response::{
    MockChatChoice, MockChatMessage, MockChatObject, MockResponse, MockToolCall, MockUsage,
    UsageDefaults,
};
use betterlite_models::catalog::BundledCatalog;
use betterlite_openai::chat::response::{
    AssistantMessage, ChatChoice, ChatResponse, ChatUsage, MessageProviderFields,
};
use betterlite_openai::chat::{FunctionCall, ToolCall, choice_finish_reason};
use betterlite_streaming::collected_assembly::counter::{CollectedCounter, count_messages};
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::provider_chunk_decode::chunk::{
    DecodeState, ProviderChunk, ProviderKind, RequestOptions,
};
use betterlite_streaming::provider_chunk_decode::creator::chunk_creator;
use betterlite_streaming::provider_chunk_decode::error::ProviderChunkError;
use betterlite_streaming::stream_chunk_shaping::ChunkShaper;
use betterlite_streaming::stream_chunk_shaping::records::{JsonValue, StreamChunk, Usage};
use betterlite_streaming::stream_chunk_shaping::usage_totals::calculate_total_usage;
use betterlite_streaming::streamed_response_assembly::response::Response;
use betterlite_streaming::streamed_response_assembly::{Request, stream_chunk_builder};
use betterlite_tokenizer::count::request::Message;
use betterlite_tokenizer::engine::tiktoken::TiktokenEngine;
use betterlite_tokenizer::engine::{Engine, assets};
use betterlite_tokenizer::selection::openai_tokenizer_encoding_name;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use serde_json::{from_value, to_value};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::task::JoinSet;
use uuid::Uuid;

// LiteLLM's mock_completion answer when the caller and the operator both leave mock_response unset
pub const DEFAULT_CONTENT: &str = "This is a mock request";
// LiteLLM builds one choice per n before it answers, so a mock caps n instead of allocating billions
pub const MAX_MOCK_CHOICES: u32 = 128;

// The mock iterator hands the wrapper a single OpenAI chunk, even when n asks for more.
pub fn supplied_chunk(
    shaper: &mut ChunkShaper,
    raw: JsonValue,
    send_stream_usage: bool,
) -> Result<Option<StreamChunk>, ProviderChunkError> {
    let mut state = DecodeState {
        model: shaper.model.clone(),
        kind: ProviderKind::Builtin,
        received_finish_reason: None,
        intermittent_finish_reason: None,
        sent_first_chunk: false,
        complete_response: String::new(),
        completion_stream: None,
        options: RequestOptions {
            send_stream_usage,
            is_function_call: false,
        },
        repeated_chunk_limit: 1,
        next_id: shaper.next_id,
    };
    let chunk = chunk_creator(shaper, &mut state, &ProviderChunk::Json(Box::new(raw)))?;
    // The wrapper counts the original chunk before removing usage from the public delta.
    if let Some(item) = &chunk {
        shaper.chunks.push(item.clone());
    }
    Ok(chunk)
}

pub async fn stream_usage(
    chunks: Vec<StreamChunk>,
    messages: Vec<Message>,
    prompt_tokens: Option<i64>,
) -> Option<Usage> {
    chunks.first()?;
    let mut jobs = JoinSet::new();
    // Building the model vocabulary and counting tokens can occupy a runtime worker for a whole call.
    jobs.spawn_blocking(move || {
        assembled_usage(&chunks, &messages, prompt_tokens)
            .unwrap_or_else(|| calculate_total_usage(&chunks))
    });
    jobs.join_next().await?.ok()
}

fn assembled_usage(
    chunks: &[StreamChunk],
    messages: &[Message],
    prompt_tokens: Option<i64>,
) -> Option<Usage> {
    let first = chunks.first()?;
    let model = first.model.as_str();
    let encoding = openai_tokenizer_encoding_name(model, &BundledCatalog::default().get());
    let data = assets::bundled(encoding)?;
    let engine = TiktokenEngine::from_bpe_file(encoding, &data).ok()?;
    let counter = CollectedCounter {
        engine: Engine::Tiktoken(Arc::new(engine)),
    };
    let count =
        || prompt_tokens.map_or_else(|| count_messages(&counter, model, Some(messages)), Ok);
    let projected: Vec<_> = from_value(to_value(chunks).ok()?).ok()?;
    let request = Request {
        chunks: Some(&projected),
        messages: Some(messages),
        count_prompt_tokens: Some(&count),
        logging: None,
        costs: &NoCosts,
        counter: &counter,
        metadata: None,
        now: first.created,
    };
    let hooks = silent_hooks().ok()?;
    let Response::Chat(chat) = stream_chunk_builder(&request, &hooks)
        .now_or_never()?
        .ok()??
    else {
        return None;
    };
    from_value(to_value(chat.usage).ok()?).ok()
}

pub enum ChatAnswer<'content> {
    Content(&'content str),
    Object(&'content MockChatObject),
}
// LiteLLM raises a sentinel before it looks at n, and builds every choice in memory after that
pub fn answer<'plan>(plan: &'plan MockPlan<'plan>) -> Result<ChatAnswer<'plan>, MockError> {
    let answer = match plan.response {
        None => ChatAnswer::Content(DEFAULT_CONTENT),
        Some(MockResponse::Text(text)) => match text.as_str() {
            "litellm.RateLimitError" => return Err(MockError::RateLimit),
            "litellm.ContextWindowExceededError" => return Err(MockError::ContextWindowExceeded),
            "litellm.InternalServerError" => return Err(MockError::InternalServerError),
            _ if text.starts_with("Exception: content_filter_policy") => {
                return Err(MockError::ContentFilter);
            }
            _ if text.starts_with("Exception: mock_streaming_error") => {
                return Err(MockError::Streaming);
            }
            _ => ChatAnswer::Content(text),
        },
        Some(MockResponse::Object(object)) => ChatAnswer::Object(object),
        Some(MockResponse::Numbers(_)) => {
            return Err(MockError::WrongType {
                field: "mock_response",
            });
        }
    };
    if let Some(count) = plan.choice_count.filter(|count| *count > MAX_MOCK_CHOICES) {
        return Err(MockError::TooManyChoices {
            count,
            limit: MAX_MOCK_CHOICES,
        });
    }
    Ok(answer)
}

pub fn response(
    plan: &MockPlan<'_>,
    usage: UsageDefaults,
    model: &str,
    id: &str,
    created: u64,
) -> Result<ChatResponse, MockError> {
    match answer(plan)? {
        ChatAnswer::Content(content) => {
            let prompt_tokens = plan.prompt_tokens.unwrap_or(usage.prompt_tokens);
            Ok(object_response(
                &MockChatObject {
                    id: Some(id.to_owned()),
                    created: Some(created),
                    model: Some(model.to_owned()),
                    object: None,
                    system_fingerprint: None,
                    service_tier: None,
                    choices: Some(content_choices(content, plan)?),
                    usage: Some(MockUsage {
                        prompt_tokens,
                        completion_tokens: usage.completion_tokens,
                        total_tokens: prompt_tokens.saturating_add(usage.completion_tokens),
                    }),
                },
                model,
                id,
                created,
            ))
        }
        ChatAnswer::Object(object) => Ok(object_response(object, model, id, created)),
    }
}

fn content_choices(content: &str, plan: &MockPlan<'_>) -> Result<Vec<MockChatChoice>, MockError> {
    let mut choices = (0..plan.choice_count.unwrap_or(1))
        .map(|index| MockChatChoice {
            index,
            message: MockChatMessage {
                role: String::from("assistant"),
                content: Some(content.to_owned()),
                tool_calls: None,
            },
            finish_reason: Some(String::from("stop")),
        })
        .collect::<Vec<_>>();
    // LiteLLM attaches mock_tool_calls to choices[0] only, even when n asks for more
    if let Some(tool_calls) = plan.tool_calls {
        let first = choices
            .first_mut()
            .ok_or(MockError::ToolCallsWithoutChoice)?;
        first.message.tool_calls = Some(tool_calls.to_vec());
    }
    Ok(choices)
}

// ChatCompletionMessageToolCall fills a uuid id and the function type, and a missing argument list is empty
fn wire_tool_call(call: &MockToolCall) -> ToolCall {
    let id = call
        .id
        .clone()
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let kind = call
        .kind
        .clone()
        .unwrap_or_else(|| String::from("function"));
    ToolCall {
        id,
        kind,
        function: FunctionCall {
            name: Some(call.function.name.clone()),
            arguments: call.function.arguments.clone().unwrap_or_default(),
        },
        passthrough: IndexMap::new(),
    }
}
fn object_response(object: &MockChatObject, model: &str, id: &str, created: u64) -> ChatResponse {
    // an object field wins over the id, timestamp and model LiteLLM generates for a mock
    let identifier = object.id.clone().unwrap_or_else(|| id.to_owned());
    let timestamp = object.created.unwrap_or(created);
    let name = object.model.clone().unwrap_or_else(|| model.to_owned());
    ChatResponse {
        id: identifier,
        object: String::from("chat.completion"),
        created: timestamp,
        model: name,
        choices: object_choices(object),
        usage: object
            .usage
            .as_ref()
            .map_or_else(ChatUsage::default, |usage| ChatUsage {
                passthrough: BTreeMap::new(),
                prompt_tokens: usage.prompt_tokens,
                completion_tokens: usage.completion_tokens,
                total_tokens: usage.total_tokens,
                prompt_tokens_details: None,
                completion_tokens_details: None,
            }),
        system_fingerprint: object.system_fingerprint.clone(),
        service_tier: object.service_tier.clone(),
        extra: IndexMap::new(),
    }
}

fn object_choices(object: &MockChatObject) -> Vec<ChatChoice> {
    object
        .choices
        .clone()
        .unwrap_or_else(|| vec![MockChatChoice::default()])
        .into_iter()
        .map(|choice| {
            let (finish_reason, native) = choice_finish_reason(choice.finish_reason.as_deref());
            ChatChoice {
                index: choice.index,
                message: AssistantMessage {
                    role: choice.message.role,
                    content: choice.message.content,
                    tool_calls: choice
                        .message
                        .tool_calls
                        .as_deref()
                        .map(|calls| calls.iter().map(wire_tool_call).collect()),
                    annotations: None,
                    audio: None,
                    refusal: None,
                    reasoning_content: None,
                    provider_specific_fields: MessageProviderFields::default(),
                },
                finish_reason: Some(finish_reason),
                logprobs: None,
                provider_specific_fields: native,
            }
        })
        .collect()
}

mod tests;
