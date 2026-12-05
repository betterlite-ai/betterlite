use std::collections::{BTreeMap, VecDeque};

use betterlite_http::error::HttpError;
use betterlite_models::usage_sum::Usage;
use betterlite_openai::chat::deployment::vertex::VertexFrameStream;
use betterlite_openai::chat::response::ChatUsage;
use betterlite_openai::stream::chunk::{Choice, Chunk, Delta, Function, ToolCall};
use betterlite_vertex::gemini_candidates::choice::{Delta as GeminiDelta, StreamChoice};
use betterlite_vertex::gemini_http::stream::GeminiHttpStream;
use betterlite_vertex::gemini_response_parts::tools::{FunctionChunk, ToolCallChunk};
use betterlite_vertex::gemini_stream::chunk::{Choice as GeminiChoice, StreamChunk};
use futures_util::stream;
use uuid::Uuid;

mod bridge;
#[rustfmt::skip]
mod streams;

pub(crate) use self::bridge::bridge;
pub(crate) use self::streams::{agent, fake, legacy};

const OBJECT: &str = "chat.completion.chunk";

// A typed Gemini chunk becomes the OpenAI frames CustomStreamWrapper emits: content, a terminal finish and the usage chunk.
pub(crate) fn gemini(source: GeminiHttpStream) -> VertexFrameStream {
    Box::pin(stream::unfold(
        GeminiState::new(source),
        |mut state| async move { state.next_frame().await.map(|item| (item, state)) },
    ))
}

struct GeminiState {
    source: GeminiHttpStream,
    pending: VecDeque<Result<Vec<u8>, HttpError>>,
    id: String,
    created: u64,
    model: String,
    service_tier: Option<String>,
    sent_first: bool,
    reason: Option<String>,
    usage: Option<Usage>,
    closed: bool,
}

impl GeminiState {
    fn new(source: GeminiHttpStream) -> Self {
        Self {
            source,
            pending: VecDeque::new(),
            id: format!("chatcmpl-{}", Uuid::new_v4()),
            created: 0,
            model: String::new(),
            service_tier: None,
            sent_first: false,
            reason: None,
            usage: None,
            closed: false,
        }
    }

    async fn next_frame(&mut self) -> Option<Result<Vec<u8>, HttpError>> {
        loop {
            if let Some(item) = self.pending.pop_front() {
                return Some(item);
            }
            if self.closed {
                return None;
            }
            match self.source.next_chunk().await {
                Some(Ok(chunk)) => self.project(chunk),
                Some(Err(error)) => {
                    tracing::warn!(message = %error, "the vertex response stream failed");
                    self.closed = true;
                    return Some(Err(HttpError::Timeout));
                }
                None => self.close(),
            }
        }
    }

    fn project(&mut self, chunk: StreamChunk) {
        self.adopt(&chunk);
        if let Some(usage) = chunk.usage {
            self.usage = Some(usage);
        }
        let mut choices = Vec::new();
        for choice in chunk.choices {
            if let GeminiChoice::Projected(choice) = choice {
                self.project_choice(*choice, &mut choices);
            }
        }
        if choices.is_empty() {
            return;
        }
        self.push(choices, None);
    }

    fn project_choice(&mut self, choice: StreamChoice, out: &mut Vec<Choice>) {
        self.reason = Some(choice.finish_reason.to_owned());
        let GeminiDelta {
            role: _role,
            content,
            reasoning_content,
            tool_calls,
            function_call,
            images: _images,
            annotations: _annotations,
            provider_specific_fields: _provider_specific_fields,
        } = choice.delta;
        let calls = tool_calls.filter(|listed| !listed.is_empty());
        let meaningful = content.as_deref().is_some_and(|text| !text.is_empty())
            || reasoning_content
                .as_deref()
                .is_some_and(|text| !text.is_empty())
            || calls.is_some()
            || function_call.is_some();
        if !meaningful {
            return;
        }
        let delta = Delta {
            role: (!self.sent_first).then(|| String::from("assistant")),
            content,
            refusal: None,
            tool_calls: calls.as_deref().map(wire_tool_calls),
            function_call: function_call.as_ref().map(wire_function),
            reasoning_content,
            thinking_blocks: None,
        };
        self.sent_first = true;
        out.push(Choice {
            index: choice.index,
            delta,
            finish_reason: None,
            logprobs: choice.logprobs,
        });
    }

    fn close(&mut self) {
        self.closed = true;
        let finish = self.reason.clone().unwrap_or_else(|| String::from("stop"));
        let choice = Choice {
            index: 0,
            delta: Delta::default(),
            finish_reason: Some(finish),
            logprobs: None,
        };
        self.push(vec![choice], None);
        if let Some(usage) = self.usage.take() {
            self.push(Vec::new(), Some(chat_usage(&usage)));
        }
    }

    fn push(&mut self, choices: Vec<Choice>, usage: Option<ChatUsage>) {
        let chunk = Chunk {
            id: self.id.clone(),
            object: String::from(OBJECT),
            created: self.created,
            model: self.model.clone(),
            choices,
            usage,
            system_fingerprint: None,
            service_tier: self.service_tier.clone(),
        };
        self.pending.push_back(encode(&chunk));
    }

    fn adopt(&mut self, chunk: &StreamChunk) {
        if !chunk.id.is_empty() {
            self.id.clone_from(&chunk.id);
        }
        if let Some(model) = chunk.model.as_ref().filter(|model| !model.is_empty()) {
            self.model.clone_from(model);
        }
        self.created = u64::try_from(chunk.created).unwrap_or(0);
        if chunk.service_tier.is_some() {
            self.service_tier.clone_from(&chunk.service_tier);
        }
    }
}

fn encode(chunk: &Chunk) -> Result<Vec<u8>, HttpError> {
    let text = serde_json::to_string(chunk).map_err(|error| {
        tracing::warn!(message = %error, "the vertex chunk could not be written");
        HttpError::Timeout
    })?;
    Ok(format!("data: {text}\n\n").into_bytes())
}

fn wire_tool_calls(calls: &[ToolCallChunk]) -> Vec<ToolCall> {
    calls
        .iter()
        .map(|call| ToolCall {
            index: call.index,
            id: Some(call.id.clone()),
            kind: Some(call.kind.to_owned()),
            function: Some(Function {
                name: Some(call.function.name.clone()),
                arguments: call.function.arguments.clone(),
            }),
        })
        .collect()
}

fn wire_function(function: &FunctionChunk) -> Function {
    Function {
        name: Some(function.name.clone()),
        arguments: function.arguments.clone(),
    }
}

fn chat_usage(usage: &Usage) -> ChatUsage {
    ChatUsage {
        prompt_tokens: u64::try_from(usage.prompt_tokens).unwrap_or(0),
        completion_tokens: u64::try_from(usage.completion_tokens).unwrap_or(0),
        total_tokens: u64::try_from(usage.total_tokens).unwrap_or(0),
        prompt_tokens_details: usage.prompt_tokens_details.as_ref().map(|details| {
            details_map(&[
                ("text_tokens", details.text_tokens),
                ("audio_tokens", details.audio_tokens),
                ("image_tokens", details.image_tokens),
                ("video_tokens", details.video_tokens),
                ("cached_tokens", details.cached_tokens),
                ("web_search_requests", details.web_search_requests),
                (
                    "google_maps_grounding_requests",
                    details.google_maps_grounding_requests,
                ),
                ("tool_use_tokens", details.tool_use_tokens),
            ])
        }),
        completion_tokens_details: usage.completion_tokens_details.as_ref().map(|details| {
            details_map(&[
                ("text_tokens", details.text_tokens),
                ("audio_tokens", details.audio_tokens),
                ("image_tokens", details.image_tokens),
                ("video_tokens", details.video_tokens),
                ("reasoning_tokens", details.reasoning_tokens),
                (
                    "accepted_prediction_tokens",
                    details.accepted_prediction_tokens,
                ),
                (
                    "rejected_prediction_tokens",
                    details.rejected_prediction_tokens,
                ),
            ])
        }),
        passthrough: BTreeMap::new(),
    }
}

fn details_map(entries: &[(&str, Option<i64>)]) -> BTreeMap<String, Option<u64>> {
    let mut map = BTreeMap::new();
    for (name, value) in entries {
        let Some(number) = *value else {
            continue;
        };
        map.insert((*name).to_owned(), Some(u64::try_from(number).unwrap_or(0)));
    }
    map
}

mod tests;
